---
title: Remote workspaces
description: Attach Thurm to thurmd on a Linux devbox or another Mac, and hand repositories to remote agents.
sidebar:
  label: Remote workspaces
---

Thurm can attach to `thurmd` running on other machines, or connect directly to
any SSH or Mosh host without a remote daemon. A remote host's panes show as a
workspace next to your local ones, with the same tabs, splits, agent sidebar,
agent switcher (⌘⇧A), and notifications. Agents keep running there when your
computer sleeps, changes networks, or quits.

See [Use Thurm](/usage/) for the full list of shortcuts.

For `thurmd` hosts (`mode = "thurmd"`, the default), the connection runs over the
system `ssh` (one tunnel per host), over Tailscale, peer-to-peer over
[Iroh](#iroh), or through a [userspace WireGuard profile](#wireguard). For hosts
without `thurmd`, [`mode = "direct"`](#direct-ssh-and-mosh) uses Thurm's
pure-Rust SSH and Mosh engine. Your phone and other devices can reach a `thurmd`
daemon without ssh over Tailscale (see
[Serve over Tailscale](#serve-over-tailscale)) or over Iroh (see [Iroh](#iroh)).
This Mac can also reach a daemon that serves over Tailscale (see
[Reach a host over Tailscale](#reach-a-host-over-tailscale)) or over Iroh.

## Add a host

```sh
thurm remote add devbox me@devbox.example.org
thurm remote add bastion bastion.YOUR-TAILNET.ts.net
thurm remote add studio --iroh 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
```

`thurm remote add NAME ADDRESS` takes one address and picks the connection from
its form. `user@host`, an ssh `Host` alias, or `ssh://user@host:port` means ssh.
A name ending in `.ts.net`, or a `wss://` or `ws://ADDRESS:PORT` address, means
the tailnet. See [Reach a host over Tailscale](#reach-a-host-over-tailscale).
The command refuses an address with a port but no scheme, and the error spells
out both readings.

For Iroh, pass `--iroh ENDPOINT_ID` with the 64-character hex ID from
`thurm iroh id` on the host. An SSH `ADDRESS` is optional; see
[Reach a host over Iroh](#reach-a-host-over-iroh).

Over ssh, the command connects once, shows the host's platform, offers to
install this build of Thurm there, and writes the entry to your config. Then it
checks everything else the host needs and offers each fix. See
[Check a host](#check-a-host). In the app, **Thurm › Remotes… › Add Host…** takes
the same address. When you run the command without a terminal, for example from
a script, it needs `--yes` or `--no`. Without either flag, it says so instead of
assuming "no".

The command writes nothing when it can't reach the host. Each reason has its
own message: ssh can't log in, the name isn't found, nothing answers in time,
something answers that isn't Thurm, the protocol differs, or Tailscale isn't
connected on this Mac. The protocol message also says which side to update. The
command also writes nothing when the daemon there is one you have already added
under another name. Every daemon keeps an identifier, and `remote add` says
`two is the same host as one; use one.` Once the app connects to a new host with
no panes, it opens a first workspace for that host in the sidebar.

The entry it writes:

```toml
[[remote]]
name = "devbox"          # shown in the sidebar; `thurm --remote devbox ...`
host = "me@devbox.example.org"   # a Host alias, user@host, or ssh://user@host:port
# socket = "/run/user/1000/thurm-1000/thurmd.sock"   # discovered when unset
# enabled = true
# clipboard_read = "ask"   # "ask", "always" or "never"
# forward_links = true     # ⌘-click on a localhost link forwards that port here
# tailnet = "wss://devbox.YOUR-TAILNET.ts.net/v1/connect"   # over Tailscale instead of ssh
# iroh = { endpoint_id = "0123456789abcdef..." }            # over Iroh QUIC instead of ssh (optional relay_url)
# wireguard = "office"     # route SSH/Mosh through [wireguard.office]
# icon = "server"          # sidebar icon preset or SF Symbol
# mode = "thurmd"          # "thurmd" (default) or "direct" (pure-Rust SSH/Mosh)
```

The app connects to every enabled `[[remote]]` in the background. Other
commands:

| Command | Purpose |
| --- | --- |
| `thurm remote list` | Hosts and their connection state |
| `thurm remote discover` | Probe tailnet peers running `thurmd` and optionally add them |
| `thurm remote status [NAME]` | State, remote build, last error, retry countdown (`--probe` for `mode = "direct"`) |
| `thurm remote install NAME` | Install this build there, and upgrade its daemon in place |
| `thurm remote doctor [NAME]` | Check what the host needs; `--fix` offers each fix, `--yes` runs them |
| `thurm remote remove NAME` | Forget a host; its daemon and panes keep running there |
| `thurm remote edit NAME ...` | Update `--ssh`, `--icon`, `--wireguard`/`--clear-wireguard`, or direct SSH/Mosh fields |
| `thurm remote ports NAME` | The ports programs in the host's panes listen on |
| `thurm remote forward NAME PORT\|URL` | Open one of the host's ports on this Mac (see [Ports](#ports)), or `--ssh-agent` |
| `thurm remote forwards [NAME]` | The forwards the app has open, and the connections each carries |
| `thurm cp SOURCE... DEST` | Copy files to or from a host, named `NAME:PATH` (see [Copying files](#copying-files)) |

**Thurm › Remotes…** lists the same hosts with their state and build, and the
selected host's checklist with a **Fix** button for each problem.

## Check a host

`thurm remote doctor devbox`, and the checklist in **Thurm › Remotes…**, check:

| Check | Fix |
| --- | --- |
| Thurm | Installs this build (see [Supported hosts](#supported-hosts)) |
| Daemon | Replaces a daemon of another build in place |
| Tunnel | Verifies Unix-socket forwarding through ssh to the daemon |
| SSH agent | Verifies the configured `ssh_agent` selector and socket |
| Lingering | `loginctl enable-linger`, or the same command with `sudo` in a tab on the host when that needs your password. Also warns on `KillUserProcesses=yes` |
| Command-line tool | Links `thurm` into `~/.local/bin`, so `ssh devbox thurm …` finds it |
| Claude Code | Runs the official installer (`https://claude.ai/install.sh`), after asking |
| Claude Code sign-in | Opens a tab running `claude` on the host, to sign in (Linux hosts) |
| Agent hooks | Checks and installs hooks for Claude Code, Codex, Pi, Antigravity (`agy`), and OpenCode |
| Agent skill | Checks and installs the `thurm` skill (`thurm skill setup`) for detected agents |
| Clipboard tools | Links `pbcopy`, `pbpaste`, `xclip`, `xsel`, `wl-copy` and `wl-paste` to `thurm` in `~/.local/share/thurm/shims`, after asking, on Linux and remote macOS hosts whose daemon runs this build. Leaves other programs already there in place and reports them |

A fix that needs you at the host, such as a password or a sign-in, runs over
`ssh -t`. From the app, it runs in a tab on this Mac. From
`thurm remote doctor --fix`, it runs in your terminal.

## Supported hosts

| Host | What gets installed |
| --- | --- |
| macOS, Apple silicon | The app's own `thurm` and `thurmd`, copied over |
| Linux x86_64 | The static `x86_64-unknown-linux-musl` build of the app's exact version |
| Linux aarch64 | The static `aarch64-unknown-linux-musl` build of the app's exact version |
| Hosts with Nix | `nix profile install` of the flake's `thurm` at the app's commit |

Thurm downloads Linux archives from the release the app came from and checks
them against the SHA-256 built into the app. It puts the files in
`~/.local/share/thurm/bin` and links `thurm` into `~/.local/bin` when that
directory exists. NixOS users can instead add the flake's `packages.thurm` to
their configuration.

Thurm never installs anything in the background. A host without Thurm, or with
another version, shows **not installed** or **upgrade needed** until you
confirm the install.

## Host requirements

- **An ssh key that works without prompting.** Thurm runs ssh with
  `BatchMode=yes`, so ssh cannot prompt for a passphrase, a password, or 2FA.
  Use a key in an agent. The 1Password SSH agent works, with its own approval
  prompt. Connect once with `ssh devbox` in a terminal to accept the host key.
- **Unix socket forwarding** in the host's `sshd` (`AllowStreamLocalForwarding
  yes`, the OpenSSH default).
- **Lingering on systemd hosts.** The daemon's socket lives in
  `$XDG_RUNTIME_DIR`, which logind deletes when your last session ends. The
  doctor's **Lingering** fix turns it on (`loginctl enable-linger $USER`).
- **Agent hooks on the host**, for exact agent status (Working, Needs input,
  Done). The host's daemon adds them when it launches an agent without them,
  and the doctor installs them for agents that are already there.

Your `~/.ssh/config` applies as usual: Host aliases, `ProxyJump`, and the
1Password `IdentityAgent`. Thurm refuses a host whose ssh config adds
`RemoteForward` or `DynamicForward` (see [Security](#security)).

## Tailscale

Tailscale is only the network. Either works:

- **Tailscale SSH**, version 1.98 or later. Earlier versions cannot forward a
  Unix socket, and the host shows **needs attention** with "unsupported channel
  type". Tailscale SSH opens the forward as root. An older Thurm daemon accepts
  only your own user and closes the forward, so the host stays **reconnecting**
  until you upgrade the daemon. Tailscale SSH's `check` action signs you in
  through a browser, and a background connection cannot do that. Use an
  `accept` rule for your own devices.
- **A regular `sshd`** reached over the tailnet.

To let the Mac reach the devbox but not the reverse, use a grant like this in
your tailnet policy. The tags are examples:

```json
{
  "grants": [
    { "src": ["tag:mac"], "dst": ["tag:devbox"], "ip": ["tcp:22"] }
  ]
}
```

With no grant from `tag:devbox` to `tag:mac`, nothing on the devbox can open a
connection to your Mac.

## Pair an iPhone or iPad

1. On the Mac, open **Thurm › Remotes… › Pair iPhone…**.
2. In the Thurm app on the phone, scan the code and confirm.
3. On the Mac, check the device name and click **Allow**.

The Mac adds the phone's keys on itself and on the remote hosts you selected, and
shows the result for each host. Nothing is added before you click **Allow**.
**Remove** revokes the access that this pairing added. It does not change earlier
access or access that your tailnet policy gives. Undo a step that you did by hand
on the host itself.

- **Connection Options** has the address, the port, the remote hosts to pair, and
  the choice to sync your list of hosts with the phone.
- If this Mac has no usable route and Iroh is off, the sheet offers **Turn On
  Iroh**.
- If another device already has the phone's name, choose on the phone to use a
  new name or to replace the other device. Replacing revokes the other device.
- A new code works for up to five minutes, and the sheet renews it while it is
  open. If the phone disconnects before you answer, return to Thurm on the phone to
  continue, or scan again.
- If `iroh.listen.discovery` is off, the sheet offers Iroh only after `thurmd`
  connects to a relay.
- If two devices use the same code before you click **Allow**, neither is added.
  If the second one comes later, your phone is still added and the sheet warns
  you. If that phone is not yours, click **Remove**.

The phone sends its keys to the Mac over a short-lived Iroh connection, even when
`[iroh.listen]` is off. It uses n0's relay, or `iroh.listen.relay_url` when that
is set. If your relay has an allowlist and refuses this connection, the sheet uses
n0's relays for pairing only, and then shows the phone's Iroh ID for you to add to
the allowlist. Pairing traffic is encrypted, but n0's relays see the IP addresses
and Iroh IDs of both devices. The code has the pairing endpoint and a temporary secret. The phone gets
the list of hosts from the Mac before you approve it, so keep the code and a copied
pairing link private.

An older app cannot use this code:

1. Open **Enter Device Key Manually** and scan the code there. If the code would
   be too large, use **Copy Pairing Link**.
2. If the app shows a device key, paste it in the sheet and click **Add Device
   Key**. A phone that uses only Tailscale needs no key. The sheet then shows
   **Sync Hosts** and **Add SSH Key** instead, for host sync and optional SSH.

When the relay cannot be reached, the sheet shows that code first.

If `~/.ssh/authorized_keys` is read-only, for example because Home Manager
manages it, the sheet shows a line. Add it to your managed configuration and
apply that.

## Serve over Tailscale

`thurmd` can also be a device on your tailnet itself, so your iPhone and other
devices reach it without Remote Login, `sshd` or `authorized_keys`:

```sh
thurm tailscale on
```

The first time, it prints a sign-in link. The link also appears under
**Settings › Remotes › Tailscale** and as a notification. Sign in with your
Tailscale account, and the daemon joins your tailnet as `thurm`. `--hostname`
changes the name. The daemon serves `wss://thurm.YOUR-TAILNET.ts.net/v1/connect`
with the tailnet's HTTPS certificate. **Pair iPhone** then gives that address to
the phone. The app connects there first and falls back to ssh. The phone
needs the Tailscale app, signed in to the same tailnet.

**Pair iPhone** also gives the phone the address of each remote host that serves
over Tailscale. The phone connects to that host's daemon directly. It connects
over ssh only when this Mac knows the host's key. When the phone reaches the
host over Tailscale alone, the host needs no host key and no device key. The Mac
must be connected to the host when you open **Pair iPhone**, so that it can ask
the host for the address.

Without a Mac, pair the phone on the host itself with `thurm pair`. Scan the QR
code in the app, confirm on the phone, and allow it in the terminal. After
the scan, the phone gets every route the host has: its Tailscale address, its
Iroh `EndpointId` and its SSH address, plus the push relay when the host's config
has one. Without HTTPS, the Tailscale addresses are the plain ones described in
[Headscale](#headscale), if the host serves them. When the host has no route at
all, the command says how to turn each on. See
[Pair the iPhone](/linux-server/#pair-the-iphone).

`thurm tailscale on` lasts until the daemon restarts. To keep it on, turn on
**Serve over Tailscale** in Settings, or run:

```sh
thurm set tailscale.enabled true
```

Who may connect:

- **Only your account**, meaning the account that signed the device in. This
  is the default. Tailscale tells the daemon who each connection is from. The
  daemon refuses anyone else, and it refuses tagged devices, which have no
  owner.
- **Every tailnet member.** Set `allow_tailnet_members = true`, or pass
  `--allow-tailnet-members`. You need this to enroll with ACL tags
  (`advertise_tags`), because a tagged device has no owner.

HTTPS needs MagicDNS and HTTPS certificates turned on for your tailnet, on the
DNS page of the admin console. `thurm tailscale status` says when one of them is
off.

### Headscale

To sign the node in to a [headscale](https://headscale.net) server instead of
Tailscale's, set its address:

```toml
[tailscale]
enabled = true
control_url = "https://headscale.example.com"
plain_listen = ":7297"
```

`control_url` is the coordination server the node signs in to. You can also set
it with `thurm set tailscale.control_url`. When it is empty, the node uses
Tailscale's server. Changing it restarts the node, and the node asks for a new
sign-in on the new server. The admin pages in the Mac app and in the status
output then say "your coordination server" and have no link.

A headscale tailnet without MagicDNS and HTTPS certificates has no `wss://`
address. On such a tailnet, `plain_listen`
(`thurm set tailscale.plain_listen :7297`) makes the node serve the same gateway
without TLS. It serves at `ws://100.x.y.z:7297/v1/connect` for each of its
tailnet addresses, and at `ws://<name>:7297/v1/connect` once the name resolves.
The tailnet's WireGuard encrypts that hop. The node admits callers by their
tailnet identity, as it does over HTTPS. A browser always sends an `Origin`
header, so the node refuses browsers on these addresses.

The phone must be on the same tailnet, through a headscale client or through the
Tailscale app signed in to the same server. **Pair iPhone** and `thurm pair` then
give the phone the plain addresses as `tailnet_plain`. The app connects
to them over the tailnet.

To serve through the machine's own Tailscale client instead, when that client is
already on the headscale tailnet, use `host_listen` (`:7297`, see above). It needs no
`control_url` of its own.

### In a browser

The same address also serves the interactive Web Cockpit. Open
`https://thurm.YOUR-TAILNET.ts.net/` in a browser on any device on your tailnet
to get your workspaces and tabs, live terminal rendering, layout controls,
inspectors, agent chat, and permission controls. The Web Cockpit is off by
default. To turn it on, run:

```sh
thurm set tailscale.web true
```

`thurm tailscale status` then prints the page's address. Release builds
include the web client. For a Thurm built from source, run
`scripts/build-web.sh` before building. Otherwise the page says the client was
not built in. Your own tailnet devices need no password or token. The daemon
admits the page as it admits the phone, by the owner that Tailscale reports for
the device. A browser that can open the page has a shell on the host. Only that
page may talk to the daemon. The daemon refuses a page from any other site,
including another `ts.net` address.

The Web Cockpit supports:

- **Layout toolbar:** `+ Tab`, `Split ←`, `Split →`, `Split ↑`, `Split ↓`,
  `Zoom`, `Local Zoom`, `Close`, and `Undo Close`.
- **Inspector drawer:** **Tasks** (live todo checklists), **Diff** (scoped Git
  diffs), **Permissions** (verbatim prompts and audit/approval controls), and
  declarative plugin inspector panels and badges.
- **Agent Chat & notices:** Structured agent transcripts with inline image
  previews, plus agent notices with **Allow Once**, **Allow for Session**,
  **Deny**, and **Deny with Reason**.
- **Terminal tools:** Find in scrollback (`Cmd+F` / `Ctrl+Shift+F`), Vim Copy
  Mode (`Cmd+Shift+C` / `Ctrl+Shift+C`), a **Font** family/size popover, theme
  sync, clickable links, and an OSC 52 clipboard fallback toast (**Copy from
  terminal**).

Browsers keep some shortcuts for themselves: Ctrl+W, Ctrl+T, and Ctrl+N. While
the page is connected, it asks before closing. In fullscreen, Chromium passes
these shortcuts to the terminal. Copy is Cmd+C on a Mac and Ctrl+Shift+C elsewhere.

#### Ephemeral share links

To give someone temporary browser access to a single pane or local workspace
without sharing your whole daemon, create an ephemeral guest share link with
`thurm share`:

```sh
thurm share --pane 12 --ttl 1800 --label "pair debug"
thurm share --workspace my-project --interactive
thurm share list
thurm share approve REQUEST_ID
thurm share deny REQUEST_ID
thurm share revoke SHARE_ID   # or --all
```

Shares default to `--read-only` and a 30-minute TTL (`--ttl 10..=86400`, default
`1800`). Read-only guests see a **Request Keyboard Control** prompt in the share
banner, where they can add a reason. Approve or deny requests from the macOS
notification or app, or with `thurm share approve` and `thurm share deny`. Pass
`--interactive` to allow typing and resizing from the start. The local daemon
cannot share remote workspaces directly.

Share URLs have the form `/s/<share_id>#<secret>`. The secret stays in the URL
fragment. The page removes it from the browser address bar with
`history.replaceState` before the WebSocket connects, and never sends it in
`?share_id=`. Active shares show the live cursors of the other viewers and a
banner that counts down to expiry. Shares require `thurm tailscale on` with
HTTPS ready, and `tailscale.web = true`.

#### Connect over Iroh

The Web Cockpit also includes a lazy-loaded browser Iroh QUIC transport
(`thurm-web-iroh`). Ordinary Cockpit URLs and `/s/<share_id>` share links keep
using WebSockets and never download the Iroh module.

To connect a browser directly to a daemon serving over [Iroh](#iroh), open the
Cockpit URL with a `#iroh=` fragment:

```text
https://thurm.YOUR-TAILNET.ts.net/#iroh=<64-hex-host-endpoint-id>
https://thurm.YOUR-TAILNET.ts.net/#iroh=<64-hex-host-endpoint-id>&relay=https%3A%2F%2Frelay.example.com
```

Keeping the target `EndpointId` and optional `relay` parameter in the URL
fragment prevents browsers from sending them in HTTP request paths.

- **Browser identity and authorization.** On first Iroh use, the browser
  generates a 32-byte Ed25519 seed and stores it in `localStorage` when
  available. If storage is blocked or writing fails, the identity lasts only
  until the page is reloaded or closed. If the daemon does not recognize the
  browser yet, the Cockpit stops reconnecting and shows a banner with the exact
  `thurm iroh authorize` command to run on the host, plus a **Retry** button. If
  your self-hosted relay uses a peer allowlist, add the browser's `EndpointId`
  from that command to the relay's allowlist too, then retry.
- **Single-tab ownership.** When the browser's Web Locks API is available and
  working, only one tab can use a given browser Iroh identity at a time. A
  second tab shows a tab conflict banner instead of evicting the active tab's
  relay registration. Without working Web Locks, use only one Iroh tab per
  identity.
- **Content Security Policy on Tailscale-served Cockpit.** By default,
  `thurm-tailnet` serves the Cockpit with a strict same-origin WebSocket-only
  `connect-src` policy. To allow `#iroh=` connections from a Tailscale-served
  Cockpit page, list the exact `https://` relay and discovery origins in
  `tailscale.web_iroh_connect_origins`.

  For default n0 relays (`#iroh=<endpoint-id>` without `relay=`):

```toml
[tailscale]
enabled = true
web = true
web_iroh_connect_origins = [
  "https://dns.iroh.link",
  "https://use1-1.relay.n0.iroh.link.",
  "https://usw1-1.relay.n0.iroh.link.",
  "https://euc1-1.relay.n0.iroh.link.",
  "https://aps1-1.relay.n0.iroh.link.",
]
```

  For an explicit custom relay (`#iroh=<endpoint-id>&relay=...`):

```toml
[tailscale]
enabled = true
web = true
web_iroh_connect_origins = [
  "https://relay.example.com",
  "https://dns.iroh.link",
]
```

Leave `web_iroh_connect_origins` empty when you do not use `#iroh=` from a
Tailscale-served Cockpit.

| Command | What it does |
| --- | --- |
| `thurm tailscale status` | State, address, account, and the sign-in link while one is needed |
| `thurm tailscale off` | Stop serving. Tailnet connections close, panes keep running, and the device stays signed in |
| `thurm tailscale login` | Ask for a new sign-in link |
| `thurm tailscale logout` | Sign the device out and forget it |
| `thurm tailscale rename NAME` | Rename the device without signing in again |
| `thurm whoami` | Who the daemon sees on this connection |

To enroll without a browser, put an auth key in a file and set
`auth_key_file`, or pass `--auth-key-file`. The daemon keeps the device's keys in
its state directory (`tailscale/`), never in the config.

If your Mac already runs Tailscale, the daemon can listen through it instead of
being a device of its own. `host_listen = ":7297"` serves on this Mac's tailnet
addresses. `serve_socket = true` gives `tailscale serve` a socket to proxy to,
and `thurm tailscale status` prints the command. Both admit only this Mac's
owner unless `host_allow_identified = true`.

The Tailscale code is a separate program, `thurm-tailnet`. It ships next to
`thurmd` in the app, the Linux archives, and the Nix package. The daemon starts
it only while serving over Tailscale. Installing Thurm on a remote host copies
it too, from builds that include it.

## Reach a host over Tailscale

This Mac can reach a host that serves over Tailscale (`thurm tailscale on`
there) the same way, without ssh:

```sh
thurm remote add bastion bastion.YOUR-TAILNET.ts.net
```

The address is the host's name on the tailnet, or its full address.
`wss://bastion.YOUR-TAILNET.ts.net/v1/connect` is for a daemon that is a device
of its own. `ws://100.x.y.z:7297` is for a daemon that listens through its
machine's Tailscale (`host_listen`). Thurm checks that the daemon answers, then
writes `tailnet` with the full address and no `host`, because the host has no
ssh target.

To use both, give the ssh target as the address and the tailnet with
`--tailnet`. The tailnet value is the host's name on the tailnet or its address,
and defaults to the ssh target's host. For example:
`thurm remote add bastion me@bastion --tailnet`. To give a host added over the
tailnet alone an ssh target later, run
`thurm remote edit bastion --ssh me@bastion`, or set **SSH target** in the
host's details in the app.

When this Mac's own Thurm device runs (`thurm tailscale on` here), the
connection goes through it, so it works with the Tailscale app stopped. When
that device is off, a full `wss://…/v1/connect` address goes through the
Tailscale app instead. `thurm remote add --tailnet` saves that form. A bare peer
name that you write into `tailnet` by hand, and a `ws://` address, work only
through Thurm's device. `thurm remote list` shows which way Thurm reaches a
host: `tailnet (node)` or `tailnet (app)`.

The host decides who gets in, as it does for your phone. By default it admits
only its own account. If you sign this Mac's Thurm device in with the same
account, the host admits it. A host that is tagged, or signed in with another
account, needs `allow_tailnet_members = true`, or `host_allow_identified = true`
for `host_listen`. It then admits everyone your tailnet policy lets reach it, so
keep that policy tight. Your policy must also let this Mac reach the host's
port 443, or the `host_listen` port.

Installing, checking, and handing off still use ssh. `thurm remote install`,
`thurm remote doctor`, and `thurm handoff` use `host`. So do starting a daemon
that isn't running and the ssh config's `LocalForward`s. On a host with no ssh
target, these commands say so and explain how to add one. With the Tailscale
app stopped, ssh can also go through Thurm's device:

```
# ~/.ssh/config
Host bastion
  ProxyCommand thurm tailscale nc %h %p
```

`thurm tailscale peers` lists the devices Thurm's device sees.

### Discover peers and sync hosts

When hosts on your tailnet run `thurm tailscale on`, find and add them without
entering URLs by hand:

```sh
thurm remote discover
thurm remote discover --all --include-plain --timeout-ms 3000
thurm remote discover --add           # add all new ready peers (or --add HOST)
```

**Thurm › Remotes…** has the same discovery list and adds a host in one click.

When you pair an iPhone or iPad, Thurm also keeps a host book signed with P-256.
Paired devices use it to sync `[[remote]]` entries that contain no secrets
(`HostBookGet`, `HostBookSyncFromConfig`, `HostBookAdopt`). Host records synced
from another device show as pending adoptions in **Thurm › Remotes…**. They keep
`clipboard_read = "ask"` and leave `wireguard` unset until you configure them on
this device.

## Direct SSH and Mosh

To connect to a machine that does not run `thurmd`, such as a router, a
container, or a bastion, add it with `--mode direct`:

```sh
thurm remote add --mode direct box me@box.example.org
thurm remote add --mode direct --transport mosh --host-key SHA256:... box me@box.example.org
thurm remote status box --probe
```

Direct hosts use Thurm's pure-Rust SSH and Mosh engine (`thurm-direct`):

- `transport`: `"mosh"` (the default), `"mosh_only"`, or `"ssh"`. The default
  transport starts `mosh-server` and falls back to SSH if `mosh-server` is
  missing or UDP is blocked.
- `user`, `identity_file`, `host_keys = ["SHA256:..."]`, `mosh_server`, and
  `mosh_ports` (a port or `START:END` range).
- **Hardware-backed SSH agents:** Configure top-level `ssh_agent` in
  `config.toml` as `"system"` (default), `"1password"`, `"secretive"`,
  `"bitwarden"`, `"yubikey_agent"`, `"gpg_agent"`, or `"custom"` (with
  `ssh_agent_socket`). For `mode = "thurmd"` hosts, `thurm remote forward NAME
  --ssh-agent` forwards the configured agent socket until you interrupt it.

## WireGuard

Thurm includes a userspace WireGuard client (`boringtun` + `smoltcp`). Remote
connections can go through a WireGuard tunnel with it, without root privileges
or a system VPN extension. This covers `mode = "thurmd"` SSH tunnels and
`mode = "direct"` SSH or Mosh. For example:

```toml
[wireguard.office]
endpoint = "vpn.example.com:51820"
server_public_key = "BASE64_PUBLIC_KEY"
private_key_file = "~/.config/thurm/wg-office.key" # mode 0600 or 0400
address = "10.0.10.2/24"
allowed_ips = ["10.0.10.0/24"]
mtu = 1280
persistent_keepalive_secs = 25

[[remote]]
name = "buildbox"
host = "me@10.0.10.10"
wireguard = "office"
```

You can also import an existing `wg-quick` `.conf` file. Thurm copies it into
`settings.toml`, or with `--link` refers to it as `config_file`. Inspect and
manage profiles in **Settings › Remotes › WireGuard** or from the CLI:

```sh
thurm wireguard import office ~/Downloads/office.conf
thurm wireguard list
thurm wireguard show office
thurm wireguard remove office --force
```

To let a Linux or Mac `thurmd` daemon accept inbound WireGuard peers directly,
see [WireGuard listener](/linux-server/#wireguard-listener).

## Iroh

`thurmd` can accept peer-to-peer QUIC connections (`ALPN thurm/1`) over Iroh
with automatic NAT traversal and relay fallback. Traffic is end-to-end encrypted
with TLS 1.3 and mutually authenticated by 64-character lowercase hexadecimal
Ed25519 `EndpointId`s. On the daemon host, the Iroh endpoint runs in an isolated
helper process (`thurmd --iroh-helper`) that passes accepted streams to `thurmd`
over a private Unix socket.

### Enable Iroh on a host

Turn on the daemon's Iroh listener with the CLI, or in
**Settings › Remotes › Iroh** (**Serve over Iroh**):

```sh
thurm iroh enable
thurm iroh id
thurm iroh status
```

On first startup of the listener, the daemon creates a `0600` Ed25519 key at
`~/.config/thurm/iroh.key` by default. To use an existing key instead, set
`iroh.listen.secret_key_file` to a `0600` private key file owned by the daemon
user. By default, `[iroh.listen]` uses
public Pkarr and DNS discovery (`discovery = true`) and n0's public relay fleet.
To point the daemon at a private relay, pass `--relay` and optionally
`--no-discovery`:

```sh
thurm iroh enable --relay https://relay.example.com --no-discovery
thurm iroh relay-check https://relay.example.com
```

See [Self-Hosted Iroh Relay](/iroh-relay/) to run your own `thurm-iroh-relay`
server. Run `thurm iroh disable` to turn `[iroh.listen]` off and reload the
daemon.

### Authorize and revoke clients

An Iroh daemon fails closed and refuses every peer that is not allowlisted.
Clients can be authorized in three ways:

- **Desktop clients.** Print the client machine's `EndpointId` with
  `thurm iroh id --client`, then authorize it on the host:

  ```sh
  thurm iroh authorize laptop CLIENT_ENDPOINT_ID
  ```

- **iPhone and iPad.** [Pair the phone from the Mac](#pair-an-iphone-or-ipad).
  The phone gets the Iroh `EndpointId` and any custom relay URL of each host that
  serves over Iroh. The Mac authorizes the phone's Iroh identity on the
  local daemon and on remotes that have an SSH management target. For a remote
  without one, run the `thurm iroh authorize` command that the sheet shows on
  that host.
- **Static config peers.** Add `[[iroh.listen.peers]]` entries with `name` and
  `endpoint_id` in `~/.config/thurm/config.toml` (up to 64 static peers).

CLI-authorized and paired peers are stored in `~/.config/thurm/iroh-peers.json`
with `0600` permissions. `thurm iroh revoke NAME` removes every pairing with
that name and closes active Iroh sessions for endpoints that are no longer
allowlisted. Use distinct names when you need to revoke clients independently:

```sh
thurm iroh revoke laptop
```

If an endpoint is also listed in `[[iroh.listen.peers]]`, CLI or phone
revocation does not disconnect it; remove its `config.toml` entry and reload the
daemon to revoke access.

Revoking a phone from **Pair iPhone…** also removes its Iroh pairing on the
local Mac and on remotes that the Mac can manage over SSH. If a remote has no
SSH management target, run `thurm iroh revoke PHONE_NAME` on the remote itself.

### Reach a host over Iroh

After authorizing your desktop client on the host, add the host with `--iroh`:

```sh
thurm remote add devbox --iroh HOST_ENDPOINT_ID
thurm remote add devbox --iroh HOST_ENDPOINT_ID --iroh-relay https://relay.example.com
```

You can combine `--iroh` with an SSH target so `thurm remote doctor`,
`thurm remote install`, and `thurm handoff` keep working over SSH while live
terminal sessions run over Iroh:

```sh
thurm remote add devbox me@devbox.example.org --iroh HOST_ENDPOINT_ID
```

`--iroh` requires `mode = "thurmd"` and cannot be combined with `--tailnet` or
`--wireguard`. `--iroh-relay` requires `--iroh`.

You can also connect from a browser using the Web Cockpit's `#iroh=` fragment.
See [Connect over Iroh](#connect-over-iroh).

## What runs where

| Setting | Comes from |
| --- | --- |
| Font, theme, appearance, key bindings, notifications, rendering | This Mac's config |
| Shell, `env`, `term`, `shell_integration`, agent presets, `[[agents.define]]` | The host's own `~/.config/thurm/config.toml` |
| OSC 52 reads, link opening, ssh forwarding | This Mac, enforced in the app. The host's config can only be stricter |

Launch presets in a remote workspace (⌘⇧P, ⌘⇧A) are the host's.

## Using remote panes

- **Workspaces.** A host's panes open in a workspace named after it. ⌘⇧O
  lists **New Workspace on devbox**. New tabs and splits in a remote workspace
  run on that host. A pane started on the host from elsewhere (`thurm --remote
  devbox launch`) goes to its workspace in the background. The agent sidebar
  and ⌘⇧A switch to it.
- **Agents.** Sidebar and switcher rows show the host: `devbox · repo · Needs
  input`. Notifications follow the same focus rules as local panes. A status
  that changed while the host was unreachable shows when the host is back.
  Thurm does not replay missed notifications.
- **Offline.** An unreachable host keeps its tabs. They show the last frame
  under **Disconnected — reconnecting…** with the retry countdown, and they
  block input. Thurm retries with a backoff of up to two minutes, and retries at
  once after sleep or a network change.
- **Restore.** After the app restarts, remote tabs come back from the saved
  layout and attach to the host's still-running panes. Tabs whose panes ended in
  the meantime close with a notice. Panes on the host that the layout doesn't
  know open as new tabs.
- **Files.** See [Files](#files).
- **Clipboard tools.** Programs on a Linux or remote macOS host that call
  `pbcopy`, `pbpaste`, `xclip`, `xsel`, `wl-copy` or `wl-paste` reach this Mac's
  clipboard once the doctor's **Clipboard tools** fix has linked them. On
  macOS hosts, the `pbcopy` and `pbpaste` shims fall back to `/usr/bin/pbcopy`
  and `/usr/bin/pbpaste` when they run detached or outside Thurm, or when no
  Thurm app with clipboard support is connected. A denial by `terminal.osc52`
  or `clipboard_read` still fails without falling back. New panes whose
  environment has no `DISPLAY` or `WAYLAND_DISPLAY` get the shims first on
  `PATH`, ahead of a `PATH` set in `[terminal.env]`. That environment is the
  daemon's, plus the host's `[terminal.env]` and what the client passes on top.
  After the shell's startup files run, the shims are put first again. If
  those files set a display, the shims come off `PATH` instead, and that
  display's own tools work. This happens through the shell integration in
  bash, zsh, and fish, and for a pane that runs a command in any shell. In an
  interactive shell without the integration, because of
  `terminal.shell_integration = false` or because it is another shell, the
  shims stay first only if its startup files keep the `PATH` they are given.
  Only the clipboard selection is this Mac's clipboard. The tools refuse
  PRIMARY and SECONDARY, which are xclip's and xsel's defaults, so use
  `xclip -selection clipboard` or `xsel -b`. Text must be UTF-8. The tools
  refuse another charset, and X11's `STRING` (`xclip -noutf8`). When the
  clipboard has no text, `pbpaste` and `xsel` print nothing and succeed, and
  `xclip` and `wl-paste` fail. Each behaves as it does with a display. What is
  checked, and where:

  | | On the host (its daemon) | On this Mac (the app) |
  | --- | --- | --- |
  | Copy, clear | the host's `terminal.osc52` is `copy` or `copy-paste` | this Mac's `terminal.osc52` is `copy` or `copy-paste` |
  | Paste | the host's `terminal.osc52` is `paste` or `copy-paste` | this Mac's `terminal.osc52` is `paste` or `copy-paste`, then the host's `clipboard_read`: asks, always, or never |
  | List the types | as a paste | as a paste, but never asks |

  An OSC 52 copy or read gets the same checks, and both sides must allow it. A
  copy, clear, or paste goes to the Thurm app that last showed the pane. If no
  app has shown it, the request goes to the only app connected. If several are
  connected and none has shown the pane, the tool asks you to show the pane in
  one. A phone, or an app without clipboard tools, that shows the pane later
  does not change which app gets the request. That app answers the request, so
  the tool learns whether it was done. A refusal on the host or on this Mac
  makes the tool fail. Listing the types
  (`xclip -selection clipboard -t TARGETS -o`, `wl-paste --list-types`) fails
  wherever reads from that host are refused, which happens with
  `clipboard_read = "never"` or when either `terminal.osc52` turns pastes off.
  Pastes carry text or a PNG image, so an agent's image paste works. A
  screenshot copied as TIFF is converted when it is at most 256 MiB and 64
  megapixels. Each paste is at most 32 MiB. At most 128 MiB can be on its way
  through the host's daemon, or queued there for a program or app that has not
  read it yet. A paste or copy over that limit is refused, and you can try
  again. A clear (`xsel -b --clear`, `wl-copy --clear`) empties the clipboard
  and leaves no type. The tools refuse options they cannot honour here instead
  of ignoring them. These options are a copy that expires (`xclip -loops`,
  `-wait`, `-sensitive`, `xsel --selectionTimeout`, `wl-copy --paste-once`),
  `xsel --append`, `--follow` and `--exchange`, another X server
  (`xclip -display`, `xsel --display`), and a pasteboard or format other than
  the general one and text (`pbcopy -pboard find`, `pbpaste -Prefer rtf`).
  `thurm clip copy`, `thurm clip paste [--type image/png]` and
  `thurm clip clear` do the same on any host. On this Mac's own panes, only
  this Mac's `terminal.osc52` applies.

## Files

To send files or folders to a remote host, drop them on a remote pane, pick
**Insert Files…**, or copy them in Finder and pick **Send Copied Files to
devbox…** in the pane's context menu. To keep copied regular files isolated in
the daemon's private Drops directory instead (for example when the shell's
working directory is read-only or shared with other users), pick **Send Copied
Files to Private Drops on devbox…**.

Pasting regular files copied in Finder keeps them in private Drops so pasting
into a shared directory never silently widens file permissions; pasting a Finder
folder asks to confirm uploading directly into the pane's working directory. A
pasted screenshot or an image dragged out of a browser is sent as `image-….png`
to private Drops. When the clipboard has text, pasting pastes the text, even
when the app that copied it also put a file on the clipboard.

While uploads are in progress, a badge in the pane header shows live progress
and opens a popover listing active and waiting transfers with individual
**Cancel** buttons; a toast also shows progress with **Cancel**. Items you drop
while others are still on their way wait in order, so the daemon types paths in
the order you dropped them. Once every entry in a batch has arrived, the
daemon pastes their top-level paths into the pane, quoted and separated by
spaces. If an entry fails before publication, or you cancel before the daemon
starts committing the batch, the daemon types nothing and removes its private
staging directory without deleting or overwriting existing files. Commit can
begin before any top-level entry is visible in the destination directory; once
commit has started, **Cancel** no longer stops publication or paste and does not
undo the commit. For direct-to-CWD uploads, once top-level entries have been
published into the working directory, a subsequent verification or paste failure
(for example if the pane closes mid-commit) leaves those already-published
entries in place rather than deleting by name in the working directory and shows
the details returned by the host in a persistent warning alert (with a **Copy
Details** button). Very long lists may abbreviate omitted names as `and N more`,
so inspect the destination directory before retrying.

Where uploads land depends on the destination and the remote daemon version:

- **Pane working directory (direct uploads, `transfer-cwd`).** Dropped files
  and recursive folders (including empty folders, excluding symlinks and special
  files), **Insert Files…**, and **Send Copied Files to devbox…** assemble in a
  private `0700` staging directory inside the pane's active shell working
  directory and publish atomically without overwriting existing entries
  (colliding names get ` (2)`, ` (3)`…). Source file and directory permissions
  are preserved, and completed direct uploads stay in the working directory
  permanently — Drops retention does not prune them.
- **Private Drops (`transfer`).** Pasted Finder regular files, pasted
  screenshots, dragged browser images, **Send Copied Files to Private Drops on
  devbox…**, and regular-file uploads to older daemons that advertise `transfer`
  without `transfer-cwd` land in Thurm's state directory under
  `drops/<pane>/<batch>/<name>`, readable only by you (`0700`). Against an older
  daemon without `transfer-cwd`, folders are refused until `thurmd` is updated.
  The state directory is `$XDG_STATE_HOME/thurm`, usually
  `~/.local/state/thurm`, and `~/Library/Application Support/Thurm` on a Mac.
  Control and invisible format characters are stripped from legacy drop names
  (at most 255 bytes), and colliding names in a batch are numbered
  (`name-2.txt`).

Limits:

| | |
|---|---|
| One file | 4 GiB |
| Entries in one drop (files and folders) | 256 (up to 32 levels deep, 4 GiB total per CWD batch) |
| Files on their way to one pane | 64 |
| Uploads not complete yet | 8 per app, 32 in all, and 512 entries in them, sent or not |
| Space left free on the host's disk | 1 GiB, and room for 10 000 more files. For Private Drops, the oldest finished drops are deleted to make room; CWD uploads never prune working-directory files and refuse admission when reserves cannot be kept |
| Private Drops retention | 24 hours after a drop completes, or after its last write if it never completes. 8 GiB and 1024 drops in all, including drops still on their way. Every file and folder counts as at least 4 KiB, an empty one too. Direct-to-CWD uploads are not pruned |

To preview a host's file on this Mac, ⌘⌥-click a path in a remote pane, or
right-click it and pick **Quick Look**. A toast shows the file coming, with
**Cancel**. Relative paths start from the pane's directory at the time you
clicked, and `~` is your home on the host. A `file://` link offers **Quick Look**
and **Download** beside **Copy Path**. **Download** saves to `~/Downloads`, with
progress and **Cancel**. The app keeps previewed files in its caches folder and
fetches them again only when they change on the host. Kept previews and previews
still downloading share 256 MiB. A preview that does not fit beside the others
stops with a message. Thurm sends only regular files, at most four at a time
from one pane. If a file changes between the request and the end of sending, the
transfer fails instead of delivering a mix of old and new content. Try again.

A host running an older Thurm keeps the earlier behavior. The host writes a
pasted or dropped image to a private file and Thurm pastes its path. Other files
insert their paths on this Mac.

### Copying files

`thurm cp` copies files between this Mac and a host from a terminal, through the
connection the app keeps to the host. A host's file is `NAME:PATH`, as `scp`
names it:

```sh
thurm cp notes.txt devbox:work/          # into a folder, under its own name
thurm cp a.png b.png devbox:shots        # several files go into a folder
thurm cp devbox:app.log .                # from the host
thurm cp devbox:app.log pi:boot.log logs # from two hosts into a folder here
thurm cp --force build.tar devbox:/srv/build.tar
```

On the host, `~` and relative paths are under your home directory there, and
`devbox:` alone is that directory. The folder a file goes into must exist. If a
file already exists at the destination, Thurm keeps it and the copy fails.
`--force` replaces it. Thurm replaces only a regular file, never a folder or a
link. Thurm writes each file next to its destination and moves it into place
once it is complete. A copy that fails, or that you stop with Ctrl-C, leaves
nothing behind. A file copied to a host keeps its permission bits. A file
copied from a host is readable by everyone (`0644`), or keeps the bits of the
file it replaced.

Thurm copies only regular files, each at most 4 GiB. One side of every copy is
this Mac. To copy between two hosts, copy to this Mac first. A name before a
colon that is not one of your hosts is an error unless a file of that name
exists here. For such a file, write `./name:with-colon`. With `--json`, the
command prints the copied files as `[{from, to, bytes}]`, where `to` is where
each file landed. Thurm must be connected to the host, and the host needs a
Thurm daemon of this version or later.

## Ports

A dev server on the host prints `http://localhost:5173`. That is the host's
port 5173, not the Mac's. When you ⌘-click the link, Thurm first opens the
host's port on this Mac. It listens on port 5173 of this Mac's loopback, on
`127.0.0.1` and `[::1]` both, so `localhost` reaches it whichever address the
browser tries. When 5173 is taken on either address, Thurm uses another free
port and keeps it for next time. Thurm carries each connection to the host's
daemon, which connects to port 5173 on the host's own loopback. Then Thurm opens
the link, pointed at the forwarded port. The first time, a toast on that pane
says where the port went (`devbox:5173 → localhost:5173`), with **Copy Link**.
An alert says it instead when the pane is gone by then, or when there was no
pane, as with Forward Port… and no window open. Thurm forwards links to
`localhost`, `127.0.0.1`, `[::1]` and `0.0.0.0`. The host's daemon connects to
`127.0.0.1`, then `[::1]`. A link to `127.0.0.1` or `[::1]` reaches only that
address, through a forward of its own. Two programs on the same port, one per
address, each open as linked. A daemon older than this build tries both
addresses for those links too. To open these links on the Mac instead, set
`forward_links = false` in the host's `[[remote]]`, or turn off
**Open localhost links through a forward** in the host's details.

Other ways to open one:

- **Shell › Forward Port…** (⌘⇧P, **Forward Port…**) lists the ports the
  focused host's panes listen on, and takes a port number or a link. When a
  pane of this Mac has focus and more than one host is connected, it first asks
  which host.
- **Shell › Processes & Ports…**: double-click a remote row with a port.
- `thurm remote forward devbox 5173` from a terminal, until you press Ctrl-C.
  `--local PORT` picks the port on the Mac. It is an error if that port already
  forwards to another port. `--no-open` only prints the URL, and `--json` prints
  `{host, remote_port, local_port, url}` without opening it.
  `thurm remote ports devbox` lists what listens on the host.
- A [plugin](/plugins/#plugins) you installed, which calls `thurm.forward.open`
  when it sees a port start listening. The
  [`dev-server`](https://github.com/nklmilojevic/thurm/tree/main/examples/plugins/dev-server)
  example opens a dev server's port as the server starts.

Thurm forwards nothing until you, or a plugin you installed, do one of these. A
port that only opens on the host stays on the host, and a host that is turned
off gets no forwards. The host's details in **Thurm › Remotes…** list its
forwards, with **Open**, **Copy Link**, and **Close**. **Open** opens the link
the forward was opened for. Each forward shows the number of connections it
carries while it carries any. ⌘⇧P also has **Copy Forward Link** and
**Close Forward** for each forward. Each of these actions first checks that the
forward is still open on the same port. Thurm neither opens nor copies a forward
that has closed in the meantime, because another program may own its port by
then. To stop forwards across hosts from one picker, open
**Shell › Close Port Forward…** (also in ⌘⇧P as **Close Port Forward…**):
filter by host name or remote or local port to close a single forward, or pick
**Close All Port Forwards** (shown when two or more forwards are open; type
`close all` or `stop all` to filter to it) to close all listed
app-managed forwards across every host. Closing a forward also ends the
connections it carries. A forward also
closes when the host is removed or turned off. It also closes when the port has
been gone from every pane of the host for 30 seconds with no connection open.
That timer does not run while Thurm can't read some of the host's processes, or
while the host is disconnected. A forward to a port that no pane listed, such as
a container or a system service, stays until you close it. One forward carries
at most 64 connections at a time.

`thurm remote forwards` lists the app's forwards from a terminal, and
`thurm remote forwards devbox` lists those of one host. Each row shows the host,
its port, the port on this Mac, the connections the forward carries now, and its
link. The numbers come from the app and are at most a moment old. A `-` means
the app does not count connections. Forwards that `thurm remote forward` opens
belong to that command, not to the app, and the list leaves them out. `--json`
prints `[{id, host, remote_port, local_port, url, connections}]`.

The host needs a Thurm daemon of this version or later. Thurm reports an older
one when you open the link.

## The CLI

`--remote NAME` sends any pane command to the host's daemon through the tunnel
the app keeps open:

```sh
thurm --remote devbox agents
thurm --remote devbox capture --pane 3 -n 40
thurm --remote devbox wait --pane 3 --agent-done --timeout 600
thurm --remote devbox launch claude
```

Pane IDs are the host's, so pass `--pane`. The current pane is a pane on this
Mac. When the app is not connected to the host, the command fails with, for
example, `devbox is not connected in Thurm (state: reconnecting)`. The CLI
never opens an ssh connection of its own for this.

## Hand off a repository

Give a local repository to an agent on a remote host. Your code goes to the
host through git. Nothing else from the Mac goes there.

From a tab in the repository, press ⌘⇧P and choose **Hand Off to devbox…**,
then an agent preset or a shell. From a terminal:

```sh
thurm handoff --remote devbox --preset claude
```

Thurm then:

1. Takes a snapshot: `HEAD`, or a WIP commit on top of it when there are
   uncommitted changes. The WIP commit includes untracked files but not ignored
   files. Your working tree, index, and stash stay as they are.
2. Pushes it over ssh to a bare mirror of the repository on the host
   (`~/.local/share/thurm/mirrors`), as `agent/<name>`.
3. Checks it out in its own worktree (`~/.local/share/thurm/worktrees`).
4. Adds a git remote `thurm-devbox` to your local repository.
5. Opens a tab on the host in that worktree, running the preset. The tab is
   listed under your local repository in the sidebar. Type the task yourself.

Several handoffs of one repository can run at once, each on its own branch.

**Getting the work back.** The agent commits. When it reaches Done or Needs
input, Thurm fetches `agent/<name>` into
`refs/remotes/thurm-devbox/agent/<name>`. **Fetch Handoff Result** (⌘⇧P) and
`thurm handoff --fetch ID` fetch on demand. Thurm never merges, checks out, or
rebases anything in your repository. Review and merge the branch yourself, and
push from the Mac. The remote host cannot push anywhere, because it has no
access to your keys.

Thurm does not copy gitignored files, such as `.env`, `node_modules`, or local
config. Set up what the agent needs on the host.

**Cleaning up.** Closing a handoff tab offers to remove its worktree. Thurm
fetches first. If the worktree has uncommitted changes or commits that are not
fetched yet, Thurm asks before deleting them. Thurm deletes the branch on the
host when your default branch already contains it, and keeps it otherwise. Your
local remote-tracking ref stays. When you close a tab while the host is
offline, Thurm cleans it up when the host is back. `thurm handoff --list` and `thurm handoff --cleanup ID` do the
same from a terminal.

## Security

Thurm assumes that remote hosts are yours and have a single user. Even so, a
host cannot reach the Mac's disk, clipboard, or credentials unless you act:

- **Clipboard reads (OSC 52 and clipboard tools).** A remote pane's read
  follows the host's `clipboard_read`. With `ask`, the default, every OSC 52
  read and every paste asks "devbox wants to read your clipboard — Allow Once /
  Always for devbox / Deny". Thurm asks one question per host at a time and
  refuses another read from that host while the question is open. A question
  left unanswered closes after 25 seconds as Deny. An answer given later, for
  example to a question in a window that stayed covered, is also a Deny and
  saves nothing. From then on, that host may ask again. With `always`, reads go
  ahead without asking. "Always" writes that value to the host's `[[remote]]`.
  With `never`, Thurm refuses them. Listing the clipboard's types
  (`xclip -selection clipboard -t TARGETS -o`, `wl-paste --list-types`) never
  asks. It reveals whether there is text or an image, not the content, and it
  is refused wherever reads are. Your `terminal.osc52` setting caps every host,
  and the host's own `terminal.osc52` can only be stricter.
- **Clipboard tools' requests** come only from programs on the host itself.
  The daemon refuses them from a phone or a tailnet caller. They go to the
  Thurm app that last showed the pane. This Mac's own daemon asks only the
  Thurm app.
- **Clipboard writes**, meaning a copy or a clipboard tool's clear, follow your
  `terminal.osc52` setting and the host's.
- **Links.** ⌘-click opens `http` and `https` links from remote panes. A link
  to the host's `localhost` opens through a forward, as described in
  [Ports](#ports). For other schemes, ⌘-click asks first. It never opens
  `file://` links, because they are paths on the host. Instead, it offers to
  copy the path, preview the file, or download it.
- **ssh.** Agent forwarding, X11 forwarding, and remote and dynamic forwards
  are always off. The only forward is the local socket for the daemon.
- **Ports.** The Mac only connects out to the host. A forward is a connection
  through the daemon's socket, and the host never reaches a port on the Mac. A
  forward opens only when you ask for one, and closing it ends its
  connections. A forward listens on loopback only (`127.0.0.1` and `[::1]`), so
  other machines can't use it. Loopback does not separate users, though. Any
  program on this Mac, run by any account logged in to it, can connect to an
  open forward and reach the host's port as you, the same as with `ssh -L`. On
  a Mac that other people use, close forwards to services that trust their
  loopback and have no password of their own when you don't need them.
- **Forwarded sites in the browser.** A forwarded link opens at `localhost` or
  `127.0.0.1` on this Mac, so the browser treats the site as one of this Mac's
  loopback sites. Browsers don't separate cookies by port. Cookies set for
  `localhost`, by a local dev server or another host's forward, are sent to the
  forwarded site, which runs on the host. Cookies that the forwarded site sets
  reach those sites too. Every port forward behaves this way. For a host you
  would not give those cookies to, keep `forward_links = false`. Its links then
  open on the Mac unchanged.
- **Files.** Only files and folders you drop, pick with **Insert Files…**,
  paste, or send with **Send Copied Files** go to the host, and only the files
  you preview or download come back. Direct-to-CWD uploads stage privately in
  the pane's working directory and publish atomically without overwriting
  existing entries; pasted regular files and images stay in Private Drops. Thurm
  writes a download into a private folder of its own inside `~/Downloads`, then
  moves it in under a free name, such as `report 2.pdf` beside an existing
  `report.pdf`. The move is a rename that never replaces a file. Thurm never
  writes into, moves, or deletes anything already in `~/Downloads`.
- **Over Tailscale.** The host admits this Mac by its Tailscale identity. On
  this Mac, the tunnel's socket and Thurm's dial socket (next to the daemon's)
  are yours alone, and the dial socket reaches tailnet devices only.
- **Over Iroh.** Every connection is end-to-end encrypted with QUIC TLS 1.3 and
  mutually authenticated by Ed25519 `EndpointId`. The daemon rejects unknown
  peers before accepting streams, runs the QUIC listener in an isolated helper
  process (`thurmd --iroh-helper`), keeps its private key (`iroh.key`) and
  paired-peer registry (`iroh-peers.json`) at `0600` with `O_NOFOLLOW`, and
  closes active Iroh sessions when CLI or phone revocation removes an endpoint
  from the allowlist. If an endpoint is also listed in `[[iroh.listen.peers]]`,
  remove that entry and reload the daemon to revoke access.

## Troubleshooting

| State | What to do |
| --- | --- |
| needs attention | ssh needs you. Read the message about the host key, authentication, or forwarding, fix the problem, then click **Retry**. Over Tailscale, either the host refused this Mac, and the message names the setting, or neither Thurm's device nor the Tailscale app is on |
| not installed | **Fix** next to Thurm in Thurm › Remotes…, or `thurm remote install NAME` |
| upgrade needed | The host runs another protocol version. Install this build. Thurm replaces the host's daemon in place, and its panes keep running. Thurm restarts a daemon too old for that after you confirm |
| reconnecting | The host is unreachable. Thurm retries on its own |

The tunnel's local end is `~/Library/Caches/Thurm/remote/NAME.sock`.
