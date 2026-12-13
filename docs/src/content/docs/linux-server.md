---
title: Linux server
---

A Linux host runs `thurmd` in the background, so its sessions outlive your
connections. You reach it from the Thurm app on your iPhone or iPad, or from
the Mac app's remote workspaces. Nothing here needs a desktop session or a
display.

## Install

The install script downloads the latest release for `x86_64` or `aarch64`,
checks its SHA-256 sum, and installs `thurm`, `thurmd` and `thurm-tailnet` into
`~/.local/share/thurm/bin`, with `~/.local/bin/thurm` linked to it:

```sh
curl -fsSL https://docs.thurm.rs/install.sh | sh
```

To install by hand, unpack the release tarball for your architecture into a
directory on your `PATH`:

```sh
curl -fsSL -O https://github.com/nklmilojevic/thurm/releases/latest/download/thurm-x86_64-unknown-linux-musl.tar.gz
tar -xzf thurm-x86_64-unknown-linux-musl.tar.gz
mkdir -p ~/.local/bin
install -m 755 thurm thurmd thurm-tailnet ~/.local/bin/
```

Use `thurm-aarch64-unknown-linux-musl.tar.gz` on ARM. The binaries are static,
so they run on any distribution.

With Nix, `nix profile install github:nklmilojevic/thurm` installs the same
programs. For a NixOS or Home Manager setup, see the module in the repository's
`nix` directory.

## Start the daemon at login

```sh
thurm daemon install-systemd
```

This writes `~/.config/systemd/user/thurmd.service`, enables it for your next
login, and starts it now if no daemon answers. systemd does not restart the unit
when it stops. After `thurm daemon stop`, the daemon stays stopped until the next
login. Remove the unit with `thurm daemon uninstall-systemd`. It leaves the
running daemon's sessions alone.

## Keep it running after you log out

By default, systemd ends your user services when your last session on the host
ends. That stops the daemon and closes its panes. Enable lingering so the daemon
outlives your logins:

```sh
sudo loginctl enable-linger "$USER"
```

`install-systemd` warns when lingering is off. `thurm remote doctor` on your Mac
checks the same for a host you have added.

## Push notifications

Agent notices reach your phone through a push relay. Set its address and
registration code on the host, then pair the phone again so the pairing code
carries them:

```sh
thurm set push.relay https://push.example.net
thurm set push.code YOUR-CODE
```

`thurm set` writes the daemon's config file and reloads it. Leave both empty to
turn notifications off.

## Pair the iPhone

You can pair the phone over Tailscale, SSH, or Iroh, and it can use any
combination of them.

**Over Tailscale, from the host.** When the host is on your tailnet and serves
over Tailscale (see [Remote](/remote/#serve-over-tailscale)), run:

```sh
thurm pair
```

It prints a QR code and the same link as text. Scan the code in the Thurm app
with **+**. The phone connects over Tailscale alone, with no ssh fallback. A
self-hosted Tailscale-compatible control server also works. The
[Remote](/remote/) page covers it.

**Over ssh, through a Mac.** You can pair a host without Thurm's tools from the
Mac. In **Thurm › Remotes… › Pair iPhone…**, **Add Device Key** adds the device
key the phone shows to the host's `authorized_keys`. A key added this way carries
the `restrict` option, which blocks terminals. The phone can reach the host but
cannot open a shell there. For a host the phone should open
shells on, add the key yourself without `restrict`, or use the Tailscale route.

**Over Iroh, through a Mac.** Enable the [Iroh listener](#iroh-listener) on the
Linux host and connect your Mac to it before opening
**Thurm › Remotes… › Pair iPhone…**. The Mac includes the host's Iroh
`EndpointId` (and custom relay URL, if set) in the pairing code and authorizes
the phone on remotes that have an SSH management target. For an Iroh-only remote
without an SSH management target, run the `thurm iroh authorize` command shown
by the pairing dialog on the Linux host. See
[Authorize and revoke clients](/remote/#authorize-and-revoke-clients).

## WireGuard listener

`thurmd` can accept inbound userspace WireGuard peers directly, without root or a
kernel WireGuard interface. Configure it with `[wireguard.listen]`:

```toml
[wireguard.listen]
enabled = true
listen = "0.0.0.0:51820"
port = 7297
private_key_file = "/etc/thurm/wg-server.key" # mode 0600 or 0400
address = "10.0.10.1/24"
mtu = 1280

[[wireguard.listen.peers]]
name = "macbook"
public_key = "BASE64_PEER_PUBLIC_KEY"
allowed_ips = ["10.0.10.2/32"]
```

The in-tunnel TCP listener admits only peers listed in
`[[wireguard.listen.peers]]`, up to 64, whose Noise peer identity it has verified.
It listens on `port`. Client profiles on macOS or iOS connect to it with
[`[wireguard.<name>]`](/remote/#wireguard).

## Iroh listener

`thurmd` can accept peer-to-peer Iroh QUIC connections without Tailscale, port
forwarding, or a public IP address. Enable it on the server, print the server's
`EndpointId`, and authorize each desktop or mobile client:

```sh
thurm iroh enable
thurm iroh id
thurm iroh authorize laptop CLIENT_ENDPOINT_ID
```

The listener runs in an isolated helper process (`thurmd --iroh-helper`) and
admits only authorized Ed25519 peers. To use a private relay instead of n0's
public relay fleet, pass `--relay https://relay.example.com --no-discovery` to
`thurm iroh enable` and see [Self-Hosted Iroh Relay](/iroh-relay/). For desktop,
iOS, and browser `#iroh=` setup, see [Iroh](/remote/#iroh).

## Web Cockpit and share links

To turn on the embedded Tailscale node and the Web Cockpit on a Linux server,
run:

```sh
thurm tailscale on
thurm set tailscale.enabled true
thurm set tailscale.web true
```

Once HTTPS is ready, any device that Tailscale authorizes on your tailnet can
open the full [Web Cockpit](/remote/#in-a-browser). You can also create scoped
[ephemeral share links](/remote/#ephemeral-share-links) with `thurm share`.

## Troubleshooting

- **The phone says the host did not accept the device's key.** Add the key on
  the Mac with **Add Device Key**. The app keeps retrying while it is open.
- **The Mac reports that `thurm` is not installed on the host.** Thurm looks in
  `~/.local/bin`, `~/.local/share/thurm/bin` and the usual Nix profile paths.
  Run `thurm --version` over ssh to see what the host's login environment finds.
- **The daemon stops when you log out.** Enable lingering, as above.
