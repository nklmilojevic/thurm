---
title: Troubleshooting
---

## The shell cannot find `thurm`

Install the CLI from **Thurm > Integrations > Install Command-Line Tool**.
Check `command -v thurm` and make sure the installation directory is on `PATH`.
Open a new shell after you change its startup file.

## The CLI cannot connect or finds no current pane

Open the app, then run:

```sh
thurm daemon status
thurm list
```

Outside a Thurm pane, specify `--pane ID` for commands that need a target.
Use `thurm close ID` and `thurm focus ID` with a positional ID.
Check that the app and CLI use the same `THURM_SOCKET` and `XDG_RUNTIME_DIR`.
`thurm daemon status` exits with `3` when the daemon is not running and `4`
when a running daemon is incompatible.
If the installed app and daemon have different versions, try
`thurm daemon upgrade`. See [Sessions](/sessions/) before stopping a daemon.

## A configuration change has no effect

Run `thurm config-path` and check that you edited that file. Run `thurm reload`
and read any error. Check TOML syntax, section names, and values against the
[reference](/configuration-reference/). A shell or environment change needs
a new process. `THURM_CONFIG_DIR` takes priority over `XDG_CONFIG_HOME`.

## Agent status or notifications are missing

Run `thurm agents` and `thurm hooks status`. Start the agent inside Thurm.
Install its hooks when you need reliable turn completion events. Check that
`agents.detect`, notifications, and macOS notification permissions are enabled.
Focused panes do not receive the same background notifications.

## A wait command times out

Exit code 124 means that the condition was not met before the timeout.
`--match` searches the visible screen. `--prompt` needs shell integration.
`--agent-done` needs hooks. Capture the pane to check its current state:

```sh
thurm capture --pane 1 -n 100
```

Replace `1` with the target ID from `thurm list`.

## Direct SSH/Mosh or WireGuard host fails to connect

For `mode = "direct"` hosts, run `thurm remote status --probe` to test live SSH
reachability and host key verification without needing `thurmd`.

- Check `ssh_agent` in `config.toml` (`system`, `1password`, `secretive`,
  `bitwarden`, `yubikey_agent`, `gpg_agent`, or `custom`) and verify your
  `identity_file` or `host_keys` (`SHA256:...` pins or `known_hosts`).
- If Mosh fails to start or UDP is blocked, verify `mosh-server` on the remote
  host (`mosh_server`), check UDP reachability for `mosh_ports`, or switch to
  `transport = "ssh"` with `thurm remote edit NAME --transport ssh`.
- For hosts using `[wireguard.<name>]`, run `thurm wireguard show NAME` to
  confirm the endpoint, addresses, and `0600`/`0400` key file permissions.

## Web Cockpit or share links do not load

- Ensure both `[tailscale] enabled = true` and `tailscale.web = true` are set
  (`thurm set tailscale.web true`).
- Run `thurm tailscale status` to verify the Tailscale node is running and its
  HTTPS certificate is ready.
- Ephemeral share URLs carry the secret in the URL fragment
  (`/s/<share_id>#<secret>`). Make sure the full URL (including `#...`) was
  copied and check `thurm share list` to confirm the share has not expired or
  been revoked.

## `thurm mcp` fails to start or denies access

- `thurm mcp` is fail-closed: outside a Thurm pane (or with `--remote`), pass
  `--workspace ID_OR_NAME`, `--pane ID`, or `--allow-all-workspaces`.
- `--http [ADDR]` accepts only loopback addresses (`127.0.0.0/8` or `::1`).
- Under `--workspace` or `--pane` scope, shared named todo lists require
  explicit `--todo-list NAME` flags.

## Build fails

Check `xcodebuild -version` and `rustc --version` against the
[requirements](/install/). Use `nix develop` for the repository toolchain.
The initial build needs network access. Run `./macos/build.sh` from the repository
root to build the Rust libraries, Swift app, and full app bundle together.

## Report a problem

Open an [issue](https://github.com/nklmilojevic/thurm/issues) with the macOS
version, Thurm version or source commit, reproduction steps, expected result,
and actual result. Include relevant command output or a small configuration
example. Remove passwords, tokens, and private terminal text before posting.
