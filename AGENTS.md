# Agent notes

This is `thurm` (**public repository** — keep business details, private hostnames, and personal operational details out of this repo).

## Three components

Thurm is three repositories, checked out side by side (`~/dev/personal/`). A change in one often
needs a change, or at least a check, in the others: before calling something done, look at what
it touches across all three.

| Repository | What it is |
|---|---|
| `thurm` (public) | The daemon (`thurmd`), CLI, the macOS and Linux apps, Go Tailscale helper (`tailnet/`), web client (`web/`), and the Rust core the iOS app compiles. |
| `thurm-ios` (private) | The iPhone and iPad app. Builds the core from `../thurm` (`build-core.sh`) and compiles the shared Mac renderer sources directly from `../thurm/macos/Sources/Thurm/`. |
| `thurm-push-relay` (private) | The Go service between `thurmd` and APNs: device registration, agent notices, silent read pushes, and Live Activity updates. |

What they share, and where a change on one side needs the other:

- **Daemon protocol** (`thurm-proto`). The iOS app speaks it through `thurm-ffi`'s `mobile`
  feature; a new or changed `Request`, `Event`, or capability (`CAP_MOBILE`, `CAP_ACTIVE_SIZE`,
  `CAP_AGENT_STREAM`, etc.) needs the app's side too. Mind the protocol window: an installed app and
  a newer daemon (or the other way round) must keep working.
- **Rust core for iOS.** `thurm-ffi` (`mobile`), `thurm-ssh`, `thurm-direct`, `thurm-mosh`, and
  `thurm-tailnet-client` build for `aarch64-apple-ios`: no process spawning or Linux-only code in
  `mobile` targets (CI clippies `aarch64-apple-ios` and `wasm32-unknown-unknown`). Changes to
  `crates/thurm-ffi/include/thurm.h` or the shared Swift sources (`Renderer.swift`,
  `GlyphAtlas.swift`, `FontShaper.swift`, `BoxDrawing.swift`, `Models.swift`, `ChromeColors.swift`,
  `ColorThemeSpec.swift`) rebuild directly into `thurm-ios`.
- **Push relay API.** `thurmd` (`crates/thurm-daemon/src/push.rs`) posts to `POST /v1/push`,
  `POST /v1/activity`, and `POST /v1/read` (a pane read elsewhere: the relay sends a silent push
  with `read: {host, pane, seq}`, and the app withdraws notices whose `seq` is not newer; a read
  without `seq` is refused), signed with the device secret (`X-Thurm-Timestamp`, `X-Thurm-Signature`:
  HMAC-SHA256 of `<timestamp>.<body>`). The app registers with `POST /v1/devices` and leaves with
  `DELETE /v1/devices/{device}`. `thurmd` forgets a device only on `404`/`410` with
  `X-Thurm-Device: unknown` and prunes a dead Live Activity follow only on `404`/`410` from
  `/v1/activity` with `X-Thurm-Activity: unknown` (any other 404/410 keeps it). Body fields,
  headers, signatures, and status codes must agree across all three repos.
- **Pairing.** The Mac's Pair iPhone sheet (`macos/Sources/Thurm/PairPhone.swift`) builds the
  `thurm://pair?d=` payload the app parses (`PairingPayload`), and manages device keys in
  `authorized_keys` under `thurm-ios:<device name>`; revoking goes through `RevokePhone` and must
  persist pending revocations across daemon disconnects.
- **Releases.** An app in TestFlight or on the App Store meets daemons of older and newer versions,
  and the deployed relay serves both: ship changes so each side tolerates the other being behind.

---

## Engineering & Security Invariants

Every PR is expected to uphold these invariants system-wide — never fix a bug at one call site and
leave its siblings unprotected.

### 1. Security & Trust Boundaries
- **Fail closed on auth/identity checks.** Always use `is_some_and(...)`, never `is_none_or(...)`,
  when verifying peer credentials (`CAP_EXT_UI`, `CAP_EXT_FORWARDS`, `clip_verified`). Never compare
  two `Option`s where `None == None` grants access (`peer.canonicalize().ok() == app.canonicalize().ok()`
  is forbidden; require `(Ok(a), Ok(b)) if a == b`).
- **Tailnet authorization boundary.** Enforce local-only restrictions uniformly at request dispatch
  for privileged operations (`RunCommand`, `SetSetting`, `ReloadConfig`, `Shutdown`, `RevokePhone`,
  `Tailscale*`, `ext` mutations). In Go `tailnet/`, close active `*http.Server` instances, mark
  `Gateway` closed on `Host.Stop()`/`Node.Disable()`, close browser WebSockets and reject
  non-empty `Origin` whenever `web == false`, and close `:80` listeners once `:443` binds.
- **Untrusted repository & completion execution.** Any `git` command invoked automatically (`git.rs`,
  `complete.rs`) must disable hooks/fsmonitor/ext-diff/textconv (`-c core.fsmonitor=false`,
  `--no-ext-diff`, `--no-textconv`, `-c core.quotepath=false`) and reject local/worktree filter
  drivers **including `[include]` / `[includeIf]` / `extensions.worktreeConfig`** (query with
  `--includes --show-scope`). Tab completion must never execute a command containing `/` or fall
  back to raw `PathBuf::from(program)`.
- **Shell quoting & escaping.**
  - POSIX single-quoting (`'` -> `'\''`) is **not safe in `fish`** (where `\'` and `\\` are escapes
    inside single quotes). Always use shell-specific quoting when invoking `user_shell() -l -c` or
    typing into a PTY, and pass `--` before the program in `env`.
  - In Swift, never escape shell words by iterating `Character` (UAX #29 grapheme clusters let
    `Prepend`/`Extend` scalars like `\u{0600}` / `\u{0301}` bypass metacharacter checks). Always
    operate on `unicodeScalars` and reject control/format/line-separator scalars.
  - Never embed single-use secrets/tokens in process `argv` (visible in `ps`/`/proc/<pid>/cmdline`);
    pass via env vars, suppress `xtrace`/`fish_trace`, and unset unconditionally.
- **Concealed text (SGR 8).** Every plain-text extraction path (`selection_text`, `screen_text`,
  `last_command`, `Terminal::capture`, `find_matches`) must blank `A_HIDDEN` cells.
- **External URLs & HTTP clients.** Validate URL schemes (`https`/`http` only) before passing
  daemon-supplied URLs (`auth_url`, etc.) to `NSWorkspace.shared.open`. Disable HTTP redirects
  (`max_redirects(0)`) on signed push requests, and reject query/fragment/userinfo in relay URLs.
- **Filesystem & symlink safety.** Never `mmap(MAP_SHARED)` untrusted/mutable files (use `pread` to
  avoid `SIGBUS` and Rust aliasing UB). When reading/unlinking temp files (`kitty` `t=t`, temp
  unpacks, `authorized_keys`), never traverse intermediate symlinks — use `O_NOFOLLOW`, `openat`/
  `unlinkat`, exclusive `0o600`/`0o700` creation, `flock` for read-modify-write, and `fsync` before
  atomic `rename`.
- **Network protocol hardening.** Maintain anti-replay state across resockets (`thurm-mosh`), avoid
  pre-auth SSH compression (`ZLIB_LEGACY`), normalize all loopback IPs/hostnames (`*.localhost`,
  `127.0.0.0/8`, `::1`, `::ffff:127.0.0.0/104`), and never return prose strings in structured
  fingerprint fields (e.g., host certificates).

### 2. Process, Concurrency & Resource Discipline
- **Locking & FD hygiene.** Hold `SPAWN_LOCK` around `fork`/`exec` (`spawn_locked`), set
  `FD_CLOEXEC` / `POSIX_SPAWN_CLOEXEC_DEFAULT`, close inherited FDs `>= 3` on daemonize, and
  snapshot `std::env::vars_os()` instead of reading raw `extern "C" environ` in multithreaded
  processes.
- **No PID-reuse races.** Centralize child `waitpid`/reaping under a single mutex owner with
  birth-time checks so two threads never race to signal/reap a recycled PID. Validate PIDs from
  files (`1..=i32::MAX`) and verify process identity before signaling.
- **Never block under hot locks or on UI main threads.** Do not perform disk I/O (`save_json`,
  `TitleReader::poll`), subprocess waits, or invoke external callbacks (`fire_frame`, `on_change`)
  while holding `pane.state`, `LocalPane`, `tailnet.inner`, or UI main-thread locks.
- **Bound everything.** Cap worker threads (prefer fallible `Builder::spawn` / bounded pools over
  panicking `std::thread::spawn`), cap frame pre-allocation (read incrementally instead of
  `vec![0u8; header_len]`), cap caches (`complete.rs`, `agent_stream` checkpoints, `kitty_pending`,
  `scrollback`, `wheel` iterations, `WriteTempFile`, OSC 52 reads, TIFF decodes), clamp timer
  durations (`checked_add`), and handle `SIGKILL`-on-cap consistently across all bounded subprocess
  callers.

### 3. FFI & Shared Metal Renderer Contracts
- **FFI (`crates/thurm-ffi`):** Validate pointers non-null before `std::slice::from_raw_parts`;
  never dereference grids after dropping mutex guards; keep locked image/grid allocations alive
  until all readers unlock (never blind LIFO `pop()` or `PaneClosed` eviction); drain in-flight
  callbacks via `RwLock` on teardown; keep `thurm.h` ABI-compatible or update macOS and `thurm-ios`
  together.
- **Shared Swift Renderer & Models (`macos/Sources/Thurm/`):** Remember `Renderer.swift`,
  `GlyphAtlas.swift`, `FontShaper.swift`, `BoxDrawing.swift`, `Models.swift`, `ChromeColors.swift`,
  and `ColorThemeSpec.swift` compile into **both** macOS and `thurm-ios`:
  - Enforce `admitImageTexture` on **all** Kitty image texture allocations (not just downscales).
  - Clamp `MTLScissorRect` strictly to `drawable.texture.width/height`.
  - Return `.stale` when finishing a mixed/torn downscale so the replacement frame schedules.
  - Return `nil` (retryable) rather than caching `.empty` on transient `GlyphAtlas` allocation failure.
  - Use clamping integer conversions (`UInt32(clamping:)`) when decoding remote JSON numbers.

---

## Local Verification Commands

Run the checks relevant to every area you touch before pushing:

```bash
# Rust tests & lints (nix develop includes cargo-nextest; outside Nix, install once with `cargo install --locked cargo-nextest`)
cargo nextest run --workspace --locked
cargo test --workspace --locked --doc
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy -p thurm-ffi --target aarch64-apple-ios --no-default-features --features mobile --locked -- -D warnings
cargo clippy -p thurm-config -p thurm-proto --target wasm32-unknown-unknown --locked -- -D warnings

# Go Tailscale helper
(cd tailnet && gofmt -l . && go vet ./... && go test -race ./...)

# macOS Swift package tests (requires libthurm_ffi.a built first if FFI changed)
(cd macos && swift test)

# Web client (when web/ or thurm-web/ changes)
(cd web && bunx tsc --noEmit && bun test src)
```

---

## Git, Worktree & PR Workflow

- **Worktrees:** Use `git twig new -b <branch> ../thurm-wt/<dir> <base>` for isolated feature/fix
  branches. Never work directly on `main` for feature/fix PRs.
- **Stacked PRs:** When a change depends on or overlaps an unmerged branch, use `gh stack`
  non-interactively (`gh stack init <branch>`, `gh stack add <branch>`, `gh stack submit --auto`,
  `gh stack view --json`, `gh stack rebase --upstack`, `gh stack merge <pr> --yes`).
- **Commits & Task Tracking:** Use conventional commit messages (`fix(daemon): ...`,
  `fix(ffi): ...`) and include `Refs: THURM-NN` on its own trailer line when tied to a Vikunja task.
- **Reviews & CI:** Every PR must pass all CI jobs and address review findings with regression
  tests covering the concrete bug/exploit before merging.
