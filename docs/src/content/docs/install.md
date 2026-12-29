---
title: Install Thurm
---

## Requirements

Thurm runs on Apple silicon with macOS 14 or later. Intel Macs are not supported.
Remote sessions can also run on Linux hosts. See [Remote](/remote/). To run
`thurmd` on a Linux server, see [Linux server](/linux-server/).

## Download

1. Download [Thurm.dmg](https://github.com/nklmilojevic/thurm/releases/latest/download/Thurm.dmg).
2. Open it and drag **Thurm** to **Applications**.
3. Eject the disk image, then open Thurm from Applications.

Release builds have a Developer ID signature, and Apple notarizes them. On the first
launch, macOS asks you to confirm that you want to open an app downloaded from
the internet. Select **Open**.

Don't run Thurm from the disk image. macOS runs apps opened there from a
temporary, read-only location. The daemon, the command-line tool and the login
item would then point at a path that disappears when you eject the image. Updates
also can't replace the app.

To get nightly builds of `main` instead, download
[Thurm-tip.dmg](https://github.com/nklmilojevic/thurm/releases/download/tip/Thurm-tip.dmg),
or select **Thurm > Update Channel > Tip** in an installed Thurm.

## Build from source

To build from source, install Xcode 26 or later and Rust stable with the
`aarch64-apple-darwin` target.

Clone the repository and enter its directory:

```sh
git clone https://github.com/nklmilojevic/thurm.git
cd thurm
```

With Nix installed, the development shell provides Rust, Python, and `gh`:

```sh
nix develop
./macos/build.sh
open macos/build/Thurm.app
```

Without Nix, put Rust on `PATH`, then run the last two commands.
The first build needs network access. It downloads the prebuilt libghostty-vt,
which is Ghostty's terminal engine, and the Swift dependencies. If your keychain has
exactly one valid Developer ID Application or Apple Development certificate, the
script signs local builds with it. macOS privacy permissions then stay in place
across rebuilds. Otherwise, the script uses an ad hoc signature. To override the
identity, use `THURM_SIGN_IDENTITY` or `macos/.sign-identity`. To force ad hoc
signing, pass `THURM_SIGN_IDENTITY=-`.

To build, install, and open the app:

```sh
./macos/build.sh --install
```

This replaces the app in `/Applications`, or in `~/Applications` if the first
path is not writable.

## Install the command-line tool

In the app, select **Thurm > Integrations > Install Command-Line Tool**.
The build script also links `thurm` into `~/.local/bin` when that directory
exists and the destination is not a regular file. Add that directory to your
shell's `PATH` if needed:

```sh
export PATH="$HOME/.local/bin:$PATH"
thurm --version
thurm --help
```

Add the `export` line to your shell configuration to keep it for new shells.
Open Thurm, then run `thurm list` to see your panes.

## Updates

[GitHub Releases](https://github.com/nklmilojevic/thurm/releases) lists all builds.
Signed release builds use Sparkle for updates. Select **Thurm > Update Channel**
to choose Release or Tip. By default, `updates.channel = "auto"` follows the
installed build. The Release channel gets tagged versions. The Tip channel gets a
nightly build of `main`, made from the newest commit that passed CI. Local builds
have no update feed or public signing key unless you configure them during the build.
See [update settings](/configuration/#updates) for background checks and downloads.

Continue with [Use Thurm](/usage/) and [Configuration](/configuration/).
