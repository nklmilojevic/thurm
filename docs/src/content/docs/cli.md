---
title: Command line
---

Install the CLI as described in [Install](/install/). Keep the app open for
commands that create or focus tabs and splits.

```sh
thurm --help
thurm split --help
thurm list
thurm --json list
```

Commands that target the current pane use `THURM_PANE_ID`, which Thurm sets in
pane processes. Outside Thurm, use an explicit pane ID from `thurm list`.
`procs` can list all panes. Use `--pane` to limit it to one pane.

## Open a pane and read its output

Run this from a Thurm pane:

```sh
pane=$(thurm split --dir right)
thurm send --pane "$pane" 'echo THURM_READY'
thurm wait --pane "$pane" --match '^THURM_READY$' --timeout 10
thurm capture --pane "$pane" -n 20
```

`send` adds Enter unless you pass `--no-enter`. It sends input to the process
in the pane, so first check that the intended shell or agent is active.
To send standard input as a bracketed paste:

```sh
printf '%s' 'Text for the active program' | thurm send --pane "$pane" --paste --no-enter -
```

## Commands

Use `thurm COMMAND --help` for the full argument list.

| Command | Purpose and main options |
| --- | --- |
| `list` (alias `ls`) | List panes |
| `pane-id` | Print the current pane ID |
| `info --pane ID` | Show pane details, including `alt_screen` (a full-screen program has the screen) and `focused` |
| `new-tab [COMMAND...]` | Append a tab in the source pane's workspace; `--pane ID` (default: current pane), `--window` (in a new workspace, in the background), `--cwd PATH`, `--hold`, `--title NAME`, `--background` (keep the focus and the selected tab), `--wait` (exit with the command's status) |
| `split [COMMAND...]` | Split a pane; `--dir right\|down\|left\|up`, `--pane ID`, `--cwd PATH`, `--hold`, `--size PERCENT` (the new pane's share), `--background`, `--wait` |
| `focus ID` | Focus a pane in the app |
| `focused` | Print the pane with keyboard focus in the app, or the last one that had it; `--history` lists them, most recent first |
| `zoom` | Zoom a pane to fill its tab; `--pane ID`, `--on`, `--off` (default: toggle) |
| `wall` | Gather the agents of the window's tabs into one grid tab, or put them back in their tabs; `--pane ID`, `--on`, `--off` (default: toggle) |
| `float` | Float a pane above its tab's splits as a card you can move and resize, or dock it back; `--pane ID`, `--on`, `--off` (default: toggle). `--frame X,Y,W,H` places the card in fractions of the tab. `--cells COL,ROW,COLSxROWS` makes its terminal that many cells, at least 2 columns, and keeps that size when the window is resized. Its first cell sits that many cells from the first cell of `--anchor PANE`, a pane in the same tab; the default anchor is the current pane. Either flag floats the pane there, or moves and resizes the card. A card can't be its own anchor, so placing the current pane in cells needs `--anchor`. `--minimize` floats the pane if needed and minimizes it to a chip. `--restore` brings a minimized card back without focusing it |
| `dock` | Dock a floating pane back into its tab's splits; `--pane ID` |
| `new-float [COMMAND...]` | Run a command (default: shell) in a new pane floating above a tab's splits; `--pane ID` (a pane of the tab), `--cwd PATH`, `--hold`, `--background`, `--wait`, `--minimized` (start it as a chip that takes no focus and no space, for a command that runs out of the way), and `--frame` / `--cells` / `--anchor` as for `float` |
| `move --to PANE` | Move a pane next to another, in any tab of the window; `--pane ID`, `--dir right\|down\|left\|up`, `--size PERCENT` |
| `swap --with PANE` | Exchange the places of two panes, in one tab or across tabs; `--pane ID` |
| `close [PANE...]` | Stop and close one or more panes; positional IDs or `-p/--pane ID`, `--undoable[=SECS]` (`1..=600`, default `120`) to quarantine for `undo-close` |
| `undo-close` | Restore the pane or pane group most recently closed as undoable |
| `equalize` | Equalize the split sizes of a pane's tab; `--pane ID` |
| `title [TEXT...]` | Set the tab title; `--pane ID`; empty text resets it |
| `workspace rename NAME...` | Rename the workspace a pane is in; `--pane ID` (`new-tab --window` prints the new pane's ID) |
| `send [TEXT...]` | Send text; `--pane ID`, `--paste`, `--no-enter`; `-` reads stdin |
| `send-keys [KEYS...]` | Send keys such as `Enter`, `Escape`, `C-c`; `--pane ID` |
| `capture` | Read visible text; `--pane ID`, `-n N`, `--scrollback`, `--ansi` |
| `wait` | Wait for a condition; see below |
| `scroll up\|down\|top\|bottom\|prev-prompt\|next-prompt` | Move the viewport; `--pane ID` |
| `clear` | Clear scrollback; `--pane ID` |
| `complete` | Show completion choices for prompt input; `--pane ID` |
| `completion SHELL` | Print the shell completion script for `thurm` itself: `bash`, `elvish`, `fish`, `powershell` or `zsh`, for example `thurm completion fish \| source`. The Nix package installs the bash, fish and zsh scripts; on macOS, the Home Manager module sets up fish for the app's CLI |
| `procs` | List processes and ports; `--pane ID`, `--ports` |
| `notify TITLE [BODY...]` | Send a desktop notification through the current terminal |
| `presets` | List agent launch presets |
| `launch PRESET` | Launch a preset; `--split DIRECTION`, `--cwd PATH` |
| `agents` | List agent panes and status |
| `agent prompt TEXT...` | Submit a prompt to the current agent; `--pane ID`, `--wait`, `--timeout SECONDS`; see [Agent prompts](/agent-prompts/) |
| `agent explain` | Show the process, status source, and detection evidence; `--pane ID` |
| `agent title [TEXT...]` | Set the current agent session's title (omit text to clear); `--pane ID` |
| `agent pending` | Show the active permission prompt and verbatim tool request for a pane; `--pane ID` |
| `agent answer` | Answer a pending permission prompt: `--pane ID`, `--prompt ID`, `--allow-unverified`, and one of `--allow-once`, `--allow-for-session`, `--deny`, or `--deny-with-reason TEXT` |
| `agent interrupt` | Interrupt a working agent in a pane; `--pane ID` |
| `agent audit` | Inspect or clear the `[agents.policy]` permission audit log; `--pane ID`, `--action allow\|deny\|escalate\|ask`, `-n/--limit N`, `--clear` |
| `agent report` / `agent release` | Report agent state and session details; see [Agent reporting](/agent-integration/) |
| `attach --pane ID` | Open an interactive terminal connection; see [Terminal attachment](/attach/) |
| `events` | Stream state changes as JSON Lines; `--pane ID`, `--filter TYPE,...`; see [Layouts and events](/workflows/) |
| `fork` | Fork an agent session (`claude`, `codex`, `pi`, `opencode`; needs hooks); `--pane ID`, `--split DIRECTION` |
| `hooks install\|uninstall\|status` | Manage hooks; `--agent claude\|codex\|pi\|agy\|opencode` |
| `skill show\|setup\|remove\|status` | Print the agent guide, or install the skill that points agents at it; `--agent claude\|agents\|agy` (`codex` is an alias for `agents`) |
| `diff` | Show a scoped git diff for a pane's repository; `--pane ID`, `--working\|--staged\|--unstaged\|--commit [REV]`, `--stat` |
| `commits` | Show recent git commits for a pane's repository; `--pane ID`, `-n/--limit N` (`1..=50`) |
| `todo` | Manage live interactive checklists; `--pane ID` or `--list NAME`; `set\|get\|lists\|clear\|show\|hide\|toggle\|group\|add\|start\|done\|next\|undo\|edit\|rm\|progress` |
| `browser` | Control native `WKWebView` browser previews; `--id ID`, `--pane ID`; `open\|navigate (go)\|reload\|close\|list (ls)\|screenshot\|console\|network\|eval\|click\|wait` |
| `task` | Manage worktree tasks, parallel Compare Arena runs, and cross-agent handoff; `new\|compare\|list (ls)\|diff\|merge\|cleanup\|handoff` |
| `action list` | List actions: `[[commands]]`, the app's menu actions and plugins' actions, with their keys |
| `action run NAME [ARGS]` | Run an action for a pane (`--pane ID`); ARGS is a JSON value, and a word that isn't JSON is taken as a string; prints what it returns. See [Plugins and scripting](/plugins/) |
| `do FILE [ARGS...]` | Run a Lua script in the daemon (`-` reads stdin); prints what it logs and returns; `--with-modules` sends the `.lua` files beside it to a `--remote` host |
| `plugin list\|new\|install\|update\|remove\|enable\|disable\|reload\|logs\|types` | Manage plugins; `new --program` for a program plugin, `install URL [--name NAME]`, `logs NAME -n LINES`. See [Plugins and scripting](/plugins/#plugins) |
| `explain` | Explain the last finished command; `--pane ID`; needs AI enabled (`[ai] enabled = true`) |
| `config-path` | Print the configuration path |
| `reload` | Reload configuration |
| `set KEY VALUE` | Write a setting and reload |
| `theme [SPEC]` | List themes, or select a theme |
| `save` | Write a session snapshot |
| `resume` | Inspect OSC 7577 program resume records; `--pane ID`, `--all`; see [Sessions](/sessions/#program-resume-osc-7577) |
| `replay export` | Export a bounded, secret-redacted asciicast v2 (`.cast`) replay; `--pane ID`, `-o/--output PATH\|-` |
| `migrate` | Preview or apply settings, colors, fonts, and keybindings from Ghostty, Alacritty, Kitty, tmux, WezTerm, iTerm2, or Zellij; `--from`, `--path`, `--output`, `--apply\|--dry-run`, `--overwrite` |
| `layout [export\|apply]` | Print layout JSON, export a tab template, or apply a template; see [Layouts and events](/workflows/) |
| `daemon ACTION` | Control the daemon; see [Sessions](/sessions/) |
| `socket-path` | Print the daemon socket path |
| `iroh status\|id\|enable\|disable\|authorize\|revoke\|relay-check` | Manage the daemon's peer-to-peer Iroh QUIC listener and peers (`id --client`, `enable [--relay URL] [--discovery\|--no-discovery]`, `authorize NAME ENDPOINT_ID`, `revoke NAME`, `relay-check [URL] [--allow-insecure-http]`; `URL` can be omitted only when `iroh.listen.relay_url` is set); see [Iroh](/remote/#iroh) and [Self-Hosted Iroh Relay](/iroh-relay/) |
| `tailscale status\|on\|off\|login\|logout\|rename` | Serve the daemon over Tailscale; see [Serve over Tailscale](/remote/#serve-over-tailscale) |
| `tailscale peers\|nc HOST PORT` | List tailnet devices, or connect to one through Thurm's own device for use as an ssh `ProxyCommand`; see [Reach a host over Tailscale](/remote/#reach-a-host-over-tailscale) |
| `pair [--name NAME] [--address HOST[:PORT]] [--link]` | Pair an iPhone or iPad with this host: scan the QR code, confirm on the phone, then allow it here. The phone gets every route the host has (Tailscale, Iroh, SSH). `--address` sets the SSH address. Live pairing needs a terminal for input and output, and a `TERM` other than `dumb`; otherwise the code is printed without it. `--link` prints only a link and `--json` the link and its payload, both without live pairing; see [Pair the iPhone](/linux-server/#pair-the-iphone) |
| `whoami` | Show who the daemon sees on this connection |
| `remote add\|list\|remove\|edit\|status\|install` | Manage remote hosts (`--mode thurmd\|direct`, `--iroh ENDPOINT_ID [--iroh-relay URL]`, direct SSH/Mosh flags, `--wireguard`, `--icon`, `--probe` on `status`); see [Remote workspaces](/remote/) |
| `remote discover` | Discover tailnet peers and probe their Thurm daemons; `--all`, `--include-plain`, `--timeout-ms MS`, `--add [HOST]`, `--yes\|--no` |
| `remote doctor [NAME]` | Check what a host needs and offer fixes; `--fix`, `--yes` |
| `remote ports NAME` | List the ports that programs in the host's panes listen on |
| `remote forward NAME PORT\|URL` | Open the host's port on this machine until interrupted, or pass `--ssh-agent` to forward the configured SSH agent socket; `--local PORT`, `--no-open`; see [Ports](/remote/#ports) |
| `remote forwards [NAME]` | List the forwards the Thurm app has open, of one host or all, with the connections each carries; see [Ports](/remote/#ports) |
| `wireguard` (alias `wg`) | Manage `[wireguard.<name>]` tunnel profiles (`list (ls)\|show\|import [--link]\|remove (rm) [--force]`) |
| `cp SOURCE... DEST` | Copy files between this machine and a remote host, named `NAME:PATH`; `--force` replaces a file at the destination; see [Copying files](/remote/#copying-files) |
| `clip copy\|paste\|clear` | Copy standard input to, paste from, or empty the clipboard of the Thurm app showing this pane, also on a remote host; `paste --type image/png`; see [Using remote panes](/remote/#using-remote-panes) |
| `open TARGETS...` | Open URLs or file paths in the Thurm app showing this pane (`--pane ID`, `--leaf`, `-v`/`--verbose` prints detected OAuth callback ports to stderr); run as `thurm-open` for `$BROWSER=thurm-open` (supports `-v`/`--verbose` as well) |
| `handoff` | Hand the repository to a remote agent; `--remote NAME`, `--preset`, `--branch agent/NAME`, `--list`, `--fetch ID`, `--cleanup ID` |
| `share` | Create or manage temporary guest share links (`--pane ID\|--workspace ID_OR_NAME`, `--read-only\|--interactive`, `--ttl SECS`, `--label LABEL`; `list\|revoke\|approve\|deny`); see [Remote workspaces](/remote/#in-a-browser) |
| `ios run\|publish\|list\|remove` | Build an iOS app and install it on your phone from anywhere: `run` (`--scheme`, `--project\|--workspace`, `--configuration`, `--note TEXT`, and xcodebuild flags after `--`), `publish APP.app [--note TEXT]`, `list`, `remove BUNDLE_ID`; see [iOS builds](#ios-builds) |
| `mcp` | Run a scoped Model Context Protocol (MCP) server over stdio or loopback HTTP (`--workspace ID\|NAME`, `--pane ID`, `--allow-all-workspaces`, `--todo-list NAME`, `--http [ADDR]`, `--token-file PATH`); see [Model Context Protocol (MCP)](#model-context-protocol-mcp) |

`new-tab`, `split`, and `new-float` need a window to show the new pane. If no window is open on a
Mac, the `thurm` in the app (`Thurm.app/Contents/Helpers/thurm`, also through the `~/.local/bin/thurm`
link) starts that app. A `thurm` installed outside the app starts no app: the pane is created and
keeps running, and the command reports that it was not shown. This is the behavior on a Mac that
runs only the daemon.

`--hold` keeps a pane open after its command exits. Use `--` before a command
when you need to separate its flags from Thurm flags:

```sh
thurm new-tab --hold -- /bin/sh -c 'printf "Task complete\n"'
```

## Wait conditions and exit codes

Choose one condition and use `--timeout SECONDS` to limit how long a script waits.

| Condition | Meaning |
| --- | --- |
| `--idle MS` | No output for this many milliseconds |
| `--prompt` | The shell is at a prompt; needs shell integration |
| `--exit` | The pane process exited |
| `--match REGEX` | A regular expression matches the visible screen |
| `--agent-free` | The agent is idle or waits for input; alias `--until-free` |
| `--agent-done` | The agent finished its turn; needs hooks |
| `--agent-waiting` | The agent waits for input |

Output silence does not prove that a task succeeded. Check the output and use
a condition that matches the task. A screen match checks the visible screen,
not all scrollback.

| Exit code | Meaning |
| --- | --- |
| `0` | Command succeeded or wait condition was met |
| `1` | Operation failed |
| `2` | Invalid CLI arguments, or `wait` when the pane exited without `--exit` |
| `3` | `daemon status`: daemon is not running |
| `4` | `daemon status`: daemon is running but incompatible (run `thurm daemon upgrade`) |
| `124` | Wait timed out |

`--remote NAME` is global: it sends the command to that host's daemon through
the tunnel the app keeps open, and fails when the app is not connected to it.
Pass `--pane` with it. See [Remote workspaces](/remote/#the-cli).

`--json` is global. Use it for structured results where the command returns
data. A command that only performs an action may print nothing.

## iOS builds

`thurm ios run` builds the Xcode project in the current folder and prints a
link. Open the link in Thurm on your phone, on any network, and tap **Install**.
First [pair your phone with this Mac](/remote/#pair-an-iphone-or-ipad): the app
travels through that connection.

iOS does not accept an install manifest from the phone itself, so one small file
must come from an `https://` address elsewhere. Before the first build, add this
to [the Mac's `config.toml`](/configuration/) and run `thurm reload`:

```toml
[ios]
manifest_url = "https://install.example.com/ios/manifest.plist"
```

Then build:

```sh
thurm ios run --scheme MyApp --note "New onboarding screen"
thurm ios publish build/Build/Products/Debug-iphoneos/MyApp.app
thurm ios list
```

- The build must be signed for development or ad hoc, with your phone in its
  provisioning profile. The phone needs Developer Mode for a development build.
- `thurm ios run` lets Xcode create or update signing certificates and profiles in
  your developer account, as it does when you run an app from its window. To
  avoid that, build the app yourself and use `thurm ios publish`.
- Keep Thurm open on the phone until the download is done.
- The daemon keeps the latest build of each app, up to 16 apps and 8 GB in total,
  and drops the oldest first. A link stops working when its build is replaced,
  dropped, or removed with `thurm ios remove`, and while `manifest_url` is empty.

### Host the manifest

The address gets the bundle ID, version, name, port and a random token in its
query (`bundle`, `version`, `title`, `port`, `token`), never the app. It answers
with a manifest that points the phone at `127.0.0.1`. The token lets anyone who
can reach this Mac's loopback download that build, so keep query strings of this
address out of access logs. This Caddy template does it. Save it as `/srv/install/ios/manifest.plist`:

```text
{{- $q := .Req.URL.Query -}}
{{- $bundle := $q.Get "bundle" -}}{{- $version := $q.Get "version" -}}{{- $title := $q.Get "title" -}}{{- $port := $q.Get "port" -}}{{- $token := $q.Get "token" -}}
{{- if not (and (regexMatch `\A[A-Za-z0-9-]{1,63}(\.[A-Za-z0-9-]{1,63}){1,8}\z` $bundle) (regexMatch `\A[0-9]{1,9}(\.[0-9]{1,9}){0,3}\z` $version) (regexMatch `\A[1-9][0-9]{3,4}\z` $port) (le (atoi $port) 65535) (regexMatch `\A[0-9a-f]{32}\z` $token) (regexMatch `\A[^\x00-\x1f\x7f]{1,64}\z` $title)) -}}
{{- httpError 400 -}}
{{- end -}}
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>items</key><array><dict>
<key>assets</key><array><dict><key>kind</key><string>software-package</string><key>url</key><string>http://127.0.0.1:{{$port}}/b/{{$token}}/app.ipa</string></dict></array>
<key>metadata</key><dict><key>bundle-identifier</key><string>{{$bundle}}</string><key>bundle-version</key><string>{{$version}}</string><key>kind</key><string>software</string><key>title</key><string>{{html $title}}</string></dict>
</dict></array></dict></plist>
```

And serve it:

```text
install.example.com {
	root * /srv/install
	handle /ios/manifest.plist {
		header Content-Type "text/xml"
		header Cache-Control "no-store"
		# These would apply to the template file, not to the manifest made from it.
		request_header -Range
		request_header -If-Range
		request_header -If-Match
		request_header -If-None-Match
		request_header -If-Modified-Since
		request_header -If-Unmodified-Since
		templates {
			mime text/xml
		}
		file_server
	}
	handle {
		respond 404
	}
	handle_errors {
		header -Content-Length
		respond "{err.status_code}" {err.status_code}
	}
}
```

## Model Context Protocol (MCP)

`thurm mcp` runs a fail-closed MCP server for external coding tools:

```sh
thurm mcp --workspace my-app
thurm mcp --pane 12 --todo-list sprint-1
thurm mcp --workspace my-app --http 127.0.0.1:0 --token-file ~/.config/thurm/mcp.token
```

- Inside a Thurm pane and without flags, the server can reach only that pane
  and the panes it opens with `pane_split`. Pass `--workspace` to limit it to
  one local workspace, `--pane` to pin one pane, `--todo-list NAME` to expose
  named shared checklists, or `--allow-all-workspaces` to allow access across
  workspaces. Outside a pane, or with `--remote`, you must pass a scope flag.
- The server uses stdio by default. With `--http [ADDR]` it uses
  Streamable-HTTP on a loopback IP (`127.0.0.0/8` or `::1`). `--token-file PATH`
  writes the generated bearer token atomically, with `0600` permissions and
  `O_NOFOLLOW`.
- It has 16 typed tools: `panes_list`, `pane_info`, `pane_split`, `pane_close`,
  `pane_send`, `pane_wait`, `pane_capture` (concealed SGR 8 text is blanked),
  `todo_lists`, `todo_get`, `todo_set`, `todo_mutate`, `todo_clear`,
  `diff_get`, `diff_commits`, `ports_list`, and `browser_open`.
