---
title: Development and documentation
sidebar:
  label: Development
---

## Source layout

| Path | Purpose |
| --- | --- |
| `macos/` | Swift app, AppKit interface, Metal rendering, and app packaging |
| `web/` | TypeScript browser client for the Web Cockpit and ephemeral shares |
| `tailnet/` | Go `thurm-tailnet` helper, Tailscale gateway, and embedded web server |
| `crates/thurm-daemon/` | Processes, panes, agent tracking, policies, WireGuard listener, and saved sessions |
| `crates/thurm-term/` | Terminal state, graphics, input encoding, replay redaction, and scrollback |
| `crates/thurm-config/` | Configuration, themes, agent definitions, hooks, policies, and `.thurm.toml` |
| `crates/thurm-proto/` | Shared messages, capabilities, extension RPC types, and layout data |
| `crates/thurm-client/` | Rust daemon client |
| `crates/thurm-ffi/` | C interface for the macOS and iOS apps (`mobile` feature) |
| `crates/thurm-cli/` | Command-line interface, `thurm mcp`, `thurm task`, `thurm browser`, `thurm share` |
| `crates/thurm-lua/` | Embedded Lua plugin runtime, script runner, and Lua type definitions |
| `crates/thurm-nvim/` | `thurm-nvim` multigrid Neovim integration |
| `crates/thurm-remote/` | Remote installer, doctor, handoffs, worktree tasks, and file transfers |
| `crates/thurm-ssh/` | Pure-Rust SSH client (`russh`) for `mode = "direct"` hosts |
| `crates/thurm-mosh/` | Pure-Rust Mosh client (SSP / AES-128-OCB) for `mode = "direct"` hosts |
| `crates/thurm-direct/` | Unified direct SSH/Mosh engine |
| `crates/thurm-wg/` | Userspace WireGuard client & server (`boringtun` + `smoltcp`) |
| `crates/thurm-tailnet-client/` | Rust client for `thurm-tailnet` |
| `crates/thurm-web/` | WebAssembly terminal core used by `web/` |
| `shell-integration/` | zsh, bash, and fish integration |

The app connects to the daemon over a Unix socket. The daemon owns terminal
processes and state. The Swift app reads screen grids through the Rust FFI and
draws them with Metal and CoreText.

See the [macOS developer guide](https://github.com/nklmilojevic/thurm/blob/main/macos/README.md)
for app builds, rendering, signing, notarization, and release setup.

## Project checks

Run from the repository root (inside `nix develop` or with the toolchain from
`rust-toolchain.toml`):

```sh
# Rust workspace tests and lints (including iOS mobile and wasm32 targets)
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy -p thurm-ffi --target aarch64-apple-ios --no-default-features --features mobile --locked -- -D warnings
cargo clippy -p thurm-config -p thurm-proto --target wasm32-unknown-unknown --locked -- -D warnings

# Go Tailscale helper
(cd tailnet && gofmt -l . && go vet ./... && go test -race ./...)

# macOS Swift package tests (build libthurm_ffi.a first if FFI changed)
cargo build --locked -p thurm-ffi
(cd macos && THURM_LIB_DIR="$PWD/../target/debug" swift test)

# Web client (when web/ or crates/thurm-web/ changes)
(cd web && bunx tsc --noEmit && bun test src)

# Release scripts and docs
uv run --no-project python -m unittest discover -s macos/release -v
(cd docs && bun install --frozen-lockfile && bun run build)
```

CI runs Rust checks on macOS and Linux (`musl`), Go checks on `tailnet/`, Web
WASM + Playwright tests on `web/`, release script checks, and the documentation
build. Build the macOS app separately with `./macos/build.sh`.

## Edit and preview these docs

The site uses [Starlight](https://starlight.astro.build/) with the
[Catppuccin theme](https://github.com/catppuccin/starlight). Install
[Bun](https://bun.sh/), or use `nix develop`. Run these commands from `docs/`:

```sh
bun install
bun run dev
```

Open the local address printed by Astro. Before you commit, run
`bun run build`. The build fails on broken internal links and anchors.

Edit pages in `docs/src/content/docs/`. Each page needs a `title` in its
frontmatter. Add new pages to `sidebar` in `docs/astro.config.mjs`. Link to other
pages by their full path, such as `/usage/`. Edit `config.example.toml` to
change the configuration reference; the page includes that file on each build.

## Publish to GitHub Pages

The repository Pages source must be **GitHub Actions**. The `Pages` workflow
builds and checks the docs, generates `appcast.xml` from published release
metadata, and uploads one site artifact. This keeps documentation and app
updates at the same site. With no published releases, it publishes only the
docs. If releases exist but feed generation fails, deployment stops.

Changes to docs and their build files on `main` publish automatically.
The `Release` workflow starts `Pages` after it publishes a build, so each
release and tip build updates the feed. A night without a tip build deploys
nothing. Maintainers can start `Pages` manually from
the Actions tab. All deployments share one concurrency group.

The release workflow only publishes release assets. It must not deploy a
separate site artifact, because a Pages deployment replaces the complete site.

The site build uses the standard [GitHub Pages Actions workflow](https://docs.github.com/en/pages/getting-started-with-github-pages/using-custom-workflows-with-github-pages).
