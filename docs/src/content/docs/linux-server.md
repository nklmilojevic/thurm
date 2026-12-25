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
registration code on the host, then pair the phone again so that it gets them:

```sh
thurm set push.relay https://push.example.net
thurm set push.code YOUR-CODE
```

`thurm set` writes the daemon's config file and reloads it. Leave both empty to
turn notifications off.

## Pair the iPhone

You can pair the phone over Tailscale, SSH, or Iroh, and it can use any
combination of them.

**From the host.** Run this in a terminal on the host:

```sh
thurm pair
```

1. Scan the QR code in the Thurm app with **+**.
2. Confirm on the phone.
3. Answer `y` when the terminal asks to allow the phone.

After the scan, the app gets every route the host has, and one is enough:

- **Tailscale**, when the daemon [serves over Tailscale](/remote/#serve-over-tailscale).
  A self-hosted Tailscale-compatible control server also works.
- **Iroh**, when the [Iroh listener](#iroh-listener) is on.
- **SSH**, when an SSH server answers on this machine and Thurm can read one of
  its public host keys (Ed25519, ECDSA or RSA) in `/etc/ssh`. The phone uses the
  machine's address on its default network and port 22. Give another one with
  `thurm pair --address HOST[:PORT]`.

When you allow the phone, Thurm adds its SSH key to `~/.ssh/authorized_keys` and
authorizes its Iroh identity, for the routes the host has. Nothing is written
before that. The SSH key lets the phone reach the daemon, but not open an SSH
terminal. If another device has the same name, the phone asks whether to use a
new name or replace that device.

If Thurm cannot write `authorized_keys`, as on NixOS systems that manage it, it
prints what to add by hand.

If the window is too small for the QR code, the command shows a link instead.
Open it on the phone while `thurm pair` still runs, and keep it private: it
contains the live code. Or enlarge the window or make its text smaller, and the
QR code is drawn when it fits. Older app versions that cannot read the compact
code can use `thurm pair --link` instead.

Pairing itself goes through an Iroh relay: `iroh.listen.relay_url` when set,
otherwise n0's public relays. When no relay answers, `thurm pair` prints a code
without live pairing and says what to add by hand.

Pairing uses a new Iroh identity each time, so a relay with an allowlist refuses
it. `thurm pair` then uses n0's public relays for this step only and says so. The
connection is encrypted, but these relays see the IP addresses and Iroh IDs of
both devices. A relay that does not answer is not replaced. If the phone was added
over Iroh, `thurm pair` then prints its Iroh ID. Add it to the relay's allowlist,
because the phone connects through your relay from then on.

For an older version of the app, open the link that
`thurm pair --link` prints. Then add what the app shows on the host:

- **SSH:** add the key line to `~/.ssh/authorized_keys`, with
  `restrict,port-forwarding ` in front.
- **Iroh:** for the line `thurm-iroh:ID NAME`, run `thurm iroh authorize NAME ID`.

**Over ssh, through a Mac.** You can pair a host without Thurm's tools from the
Mac. When you [pair the phone](/remote/#pair-an-iphone-or-ipad) with the host
selected, the Mac adds the phone's key to the host's `authorized_keys`. A key added this way carries
the `restrict` option, which blocks terminals. The phone can reach the host but
cannot open a shell there. For a host the phone should open
shells on, add the key yourself without `restrict`, or use the Tailscale route.

**Over Iroh, through a Mac.** Enable the [Iroh listener](#iroh-listener) on the
Linux host and connect your Mac to it before opening
**Thurm › Remotes… › Pair iPhone…**. The Mac gives the phone the host's Iroh
`EndpointId` (and custom relay URL, if set) and authorizes the phone on remotes that have an SSH management target. For an Iroh-only remote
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
