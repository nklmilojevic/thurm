---
title: Troubleshooting
---

## The shell cannot find `thurm`

Install the CLI from **Thurm > Integrations > Install Command-Line Tool**.
Run `command -v thurm` and check that the installation directory is on `PATH`.
Open a new shell after you change its startup file.

## The CLI cannot connect or finds no current pane

Open the app, then run:

```sh
thurm daemon status
thurm list
```

Outside a Thurm pane, pass `--pane ID` to commands that need a target.
Give `thurm close ID` and `thurm focus ID` the ID as a positional argument.
Check that the app and CLI use the same `THURM_SOCKET` and `XDG_RUNTIME_DIR`.
`thurm daemon status` exits with `3` when the daemon is not running and `4`
when a running daemon is incompatible.
If the installed app and daemon have different versions, try
`thurm daemon upgrade`. Read [Sessions](/sessions/) before you stop a daemon.

## A configuration change has no effect

Run `thurm config-path` and check that you edited that file. Run `thurm reload`
and read any error. Check TOML syntax, section names, and values against the
[reference](/configuration-reference/). A shell or environment change applies only
to new processes. `THURM_CONFIG_DIR` takes priority over `XDG_CONFIG_HOME`.

## Agent status or notifications are missing

Run `thurm agents` and `thurm hooks status`. Start the agent inside Thurm.
Install the agent's hooks if you need reliable turn completion events. Check that
`agents.detect`, notifications, and macOS notification permissions are enabled.
Focused panes do not get the notifications that background panes get.

## A wait command times out

Exit code 124 means that the condition was not met before the timeout.
`--match` searches the visible screen. `--prompt` needs shell integration.
`--agent-done` needs hooks. Capture the pane to check its current state:

```sh
thurm capture --pane 1 -n 100
```

Replace `1` with the target ID from `thurm list`.

## Direct SSH/Mosh or WireGuard host fails to connect

For `mode = "direct"` hosts, run `thurm remote status --probe`. It checks that
Thurm can reach the host over SSH and verify its host key. It does not need `thurmd`.

- Check `ssh_agent` in `config.toml`. Its value is `system`, `1password`, `secretive`,
  `bitwarden`, `yubikey_agent`, `gpg_agent`, or `custom`. Then check your
  `identity_file`, or your `host_keys` with `SHA256:...` pins or `known_hosts`.
- If Mosh fails to start or UDP is blocked, check `mosh-server` on the remote
  host and the `mosh_server` setting. Check that UDP reaches `mosh_ports`. You can
  also switch to `transport = "ssh"` with `thurm remote edit NAME --transport ssh`.
- For hosts that use `[wireguard.<name>]`, run `thurm wireguard show NAME` to
  check the endpoint, the addresses, and the `0600`/`0400` key file permissions.

## Web Cockpit or share links do not load

- Check that both `[tailscale] enabled = true` and `tailscale.web = true` are set.
  To set the second one, run `thurm set tailscale.web true`.
- Run `thurm tailscale status` to check that the Tailscale node is running and its
  HTTPS certificate is ready.
- An ephemeral share URL has its secret in the URL fragment, as in
  `/s/<share_id>#<secret>`. Check that you copied the full URL, including the
  `#...` part. Run `thurm share list` to check that the share has not expired and
  was not revoked.

## `thurm mcp` fails to start or denies access

- `thurm mcp` fails closed. Outside a Thurm pane, or with `--remote`, pass
  `--workspace ID_OR_NAME`, `--pane ID`, or `--allow-all-workspaces`.
- `--http [ADDR]` accepts only loopback addresses: `127.0.0.0/8` or `::1`.
- With `--workspace` or `--pane` scope, each shared named todo list needs its own
  `--todo-list NAME` flag.

## Build fails

Check `xcodebuild -version` and `rustc --version` against the
[requirements](/install/). Use `nix develop` for the repository toolchain.
The first build needs network access. Run `./macos/build.sh` from the repository
root. It builds the Rust libraries, the Swift app, and the full app bundle in one step.

## Report a problem

Open an [issue](https://github.com/nklmilojevic/thurm/issues) with the macOS
version, Thurm version or source commit, reproduction steps, expected result,
and actual result. Include relevant command output or a small configuration
example. Remove passwords, tokens, and private terminal text before you post.
