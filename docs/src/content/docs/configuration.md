---
title: Configuration
---

Thurm uses TOML. All settings are optional. Unset settings use their defaults.
Find the active file with:

```sh
thurm config-path
```

The default is `~/.config/thurm/config.toml`. `THURM_CONFIG_DIR` overrides the
configuration directory. Otherwise, `XDG_CONFIG_HOME` changes the base directory
to `$XDG_CONFIG_HOME/thurm`. Set these variables before you start the app and CLI.

Create the parent directory if needed. Press **Cmd+,** to open **Thurm > Settings…**.
Changes in the Settings window are saved to `settings.toml` beside `config.toml`
and apply at once. To open `config.toml` itself, use **Help > Open Configuration File**.
After you edit `config.toml`, run `thurm reload` or press **Cmd+Shift+,**.

## Example

```toml
[font]
size = 14.0
ligatures = true

[window]
tab_style = "native"
option_as_alt = "left"

[colors]
theme = "light:catppuccin-latte,dark:catppuccin-mocha"

[session]
quit = "detach"
```

Use the [complete reference](/configuration-reference/) for defaults, value
ranges, and optional settings. Copy only the sections you need. Do not repeat
a TOML section header when you add more settings to that section.

## Change settings from the CLI

```sh
thurm set font.size 14.0
thurm set font.ligatures true
thurm set window.tab_style native
thurm theme
thurm theme nord
```

`set` writes the setting and reloads the configuration. Strings can be bare.
Other values use TOML syntax. Quote arrays to protect them from your shell:

```sh
thurm set font.features '["ss01", "zero"]'
```

`thurm theme` lists available themes. A theme can also be a file path.
The `light:NAME,dark:NAME` form follows the system appearance. Explicit color
settings override theme colors.

## Settings groups

| Section | Controls |
| --- | --- |
| `ssh_agent`, `ssh_agent_socket` | Top-level SSH agent selection (`system`, `1password`, `secretive`, `bitwarden`, `yubikey_agent`, `gpg_agent`, `custom`) |
| `font` | Family, size, ligatures, spacing, fallback fonts, and symbols |
| `window` | Padding, opacity, blur, initial size, tabs, sidebar, menu bar icon, and pane appearance |
| `cursor` | Shape, blink, thickness, and animated cursor trail shaders (`shader`, `shader_custom_path`, `shader_min_distance`) |
| `colors` | Theme, linear blending, icon tinting, and individual colors |
| `terminal` | Shell, scrollback, protocols, selection, command block display options, URL scheme trust policy, and shell integration |
| `terminal.env` | Environment variables for shell processes |
| `session` | Saved sessions, encrypted scrollback, idle suspend, quit behavior, program resume (OSC 7577), and agent resume |
| `security` | Secure input and paste confirmation |
| `notifications` | Agent, command, program, and bell notifications |
| `agents` | Detection, default view (`terminal` or `chat`), launch presets, custom definitions, and `[agents.policy]` guardrails |
| `programs` | Known program detection, display names, Neovim split delegation, and custom program definitions |
| `ai` | Optional AI backends (`apple`, `ollama`, `mlx`, `openai_compatible`) |
| `plugins` | Turn Lua and program plugins on or off, and pass `[plugins.settings]` |
| `updates` | Update channel, background checks, automatic downloads, and quiet idle relaunch |
| `quick_terminal` | Global slide-down quick terminal hotkey, placement, and size |
| `push` | Push relay settings for iOS/iPadOS agent notifications |
| `tailscale` | Embedded Tailscale node, host listener, headscale `control_url`, and Web Cockpit (`web`) |
| `wireguard` | Userspace WireGuard profiles (`[wireguard.<name>]`) and daemon listener (`[wireguard.listen]`) |
| `remote` | `[[remote]]` hosts in `thurmd` or `direct` SSH/Mosh mode |
| `keybindings` | Single chords, multi-key `>` sequences, and modal keymaps mapped to action names |
| `commands` | Your own commands, in the command palette and on keys |
| `on` | Commands the daemon runs when something happens in a pane |

Shell and environment changes apply to new processes. They do not change the
environment of shells that are already running.

### Agent attention on macOS

Under `[agents]`, three keys control how macOS surfaces background coding agents
that wait for input or permission:

- `bring_to_middle` (default `true`): shows a centered card stack for waiting
  background agents after a typing pause. Set it to `false` to turn off
  automatic cards.
- `bring_to_middle_pause_ms` (default `800`, range `200`–`5000`): delay after
  the last keystroke before a new card appears. Values outside the range are
  clamped.
- `parked_urgency_sort` (default `true`): orders minimized floating pane chips
  by urgency, then by when each wait started.

When `bring_to_middle` is `false`, **Shift+Cmd+U** (`peek_next_waiting_agent`)
still peeks the longest-waiting agent.

## Search workspaces, tabs, panes, and agents

Press **Cmd+P** or select **Shell > Go to Anything…** to open the search picker.
Search by title, agent name, repository, directory, branch, or host. The picker
includes tabs and panes in hidden workspaces. Each result shows its type and
location. Local targets use the host name `local`.

Use **Up** and **Down** to select a result. Press **Return** to activate it, or
**Escape** to cancel. You can also double-click a result. A tab result keeps the
current pane selection in that tab. A pane or agent result selects that pane.

**Cmd+Shift+P** still opens the command palette. **Cmd+Shift+O** still opens the
workspace picker, and **Cmd+Shift+A** still opens the agent picker. To add another
shortcut for the search picker, bind it to `go_to_anything`. To release Cmd+P for
a terminal program, bind `"cmd+p"` to `"none"`.

## Key bindings

`[keybindings]` maps a key combination to an action. The actions are the menu
item names in the table below. The action keeps its own shortcut, but the menu
shows yours. Any other action loses the combination. Map a combination to
`none` to remove it.

```toml
[keybindings]
"cmd+shift+d" = "split_right"
"cmd+e" = "split_down"
"cmd+k" = "none"
```

A combination is modifiers and a key joined by `+`. The modifiers are `cmd`,
`ctrl`, `alt` (or `opt`) and `shift`. The key is a letter, digit or symbol, `f1`
to `f35`, or one of `enter`, `tab`, `space`, `esc`, `backspace`, `delete`,
`left`, `right`, `up`, `down`, `home`, `end`, `page_up`, `page_down`, `plus`,
`minus`, `equal`, `comma`, `period`, `slash`, `backslash`, `semicolon`, `quote`,
`grave`, `left_bracket` and `right_bracket`. If Thurm cannot parse a
combination or does not know an action, it shows a warning when the
configuration loads and keeps the defaults.

| Action | Menu item |
| --- | --- |
| `about` | Thurm > About Thurm |
| `open_config` | Thurm > Settings… |
| `reload_config` | Thurm > Reload Configuration |
| `remotes` | Thurm > Remotes… |
| `secure_keyboard_entry` | Thurm > Secure Keyboard Entry |
| `hide` | Thurm > Hide Thurm |
| `hide_others` | Thurm > Hide Others |
| `show_all` | Thurm > Show All |
| `quit` | Thurm > Quit Thurm |
| `new_tab` | Shell > New Tab |
| `new_workspace` | Shell > New Workspace |
| `new_agent_task` | Shell > New Agent Task… |
| `compare_arena` | Shell > Compare Agents in Arena… |
| `switch_workspace` | Shell > Switch Workspace… |
| `switch_agent` | Shell > Switch to Agent… |
| `agent_attention_inbox` | Shell > Agent Attention Inbox… |
| `peek_next_waiting_agent` | Shell > Peek Next Waiting Agent |
| `go_to_anything` | Shell > Go to Anything… |
| `agent_wall` | Shell > Agent Wall |
| `rename_workspace` | Shell > Rename Workspace… |
| `close_workspace` | Shell > Close Workspace… |
| `split_right` | Shell > Split Right |
| `split_down` | Shell > Split Down |
| `new_browser` | Shell > New Browser Preview… |
| `browser_pick_element` | Shell > Pick Browser Element |
| `browser_toggle_address_bar` | Shell > Hide Browser Address Bar |
| `copy_pane_id` | Shell > Copy Pane ID |
| `copy_session_link` | Shell > Copy Session Link |
| `export_replay` | Shell > Export Session Replay… |
| `command_palette` | Shell > Command Palette… |
| `processes` | Shell > Processes & Ports… |
| `forward_port` | Shell > Forward Port… |
| `close_port_forward` | Shell > Close Port Forward… |
| `close_pane` | Shell > Close Pane |
| `close_tab` | Shell > Close Tab |
| `undo_close` | Shell > Undo Close |
| `copy` | Edit > Copy |
| `enter_copy_mode` | Edit > Enter Copy Mode |
| `paste` | Edit > Paste |
| `insert_path` | Edit > Insert Path… |
| `insert_files` | Edit > Insert Files… |
| `insert_photos` | Edit > Insert Photos… |
| `select_all` | Edit > Select All |
| `clear_screen` | Edit > Clear Screen |
| `clear_scrollback` | Edit > Clear Scrollback |
| `explain` | Edit > Explain Last Command |
| `previous_command_block` | Edit > Jump to Previous Command Block |
| `next_command_block` | Edit > Jump to Next Command Block |
| `copy_command_output` | Edit > Copy Command Output |
| `toggle_fold_command_block` | Edit > Fold/Unfold Command Block |
| `pin_command_output` | Edit > Pin Command Output |
| `send_failure_to_agent` | Edit > Send Failure to Agent… |
| `find` | Edit > Find… |
| `find_next` | Edit > Find Next |
| `find_previous` | Edit > Find Previous |
| `increase_font_size` | View > Increase Font Size |
| `decrease_font_size` | View > Decrease Font Size |
| `reset_font_size` | View > Reset Font Size |
| `toggle_tab_style` | View > Tabs in Sidebar |
| `toggle_sidebar_group_by_repo` | View > Group Tabs by Repository |
| `toggle_sidebar_all_workspaces` | View > Tabs from All Workspaces |
| `toggle_sidebar_by_host` | View > Tabs by Host |
| `toggle_sidebar_active_only` | View > Only Active Tabs |
| `toggle_sidebar_compact` | View > Compact Tabs |
| `toggle_sidebar_usage_claude` | View > Usage Limits in Sidebar > Claude Code |
| `toggle_sidebar_usage_codex` | View > Usage Limits in Sidebar > Codex |
| `toggle_sidebar_usage_agy` | View > Usage Limits in Sidebar > Antigravity |
| `toggle_sidebar` | View > Hide Sidebar |
| `toggle_todo_inspector` | View > Show Todo Inspector |
| `toggle_pane_chat` | View > Show Agent Chat |
| `toggle_chat_terminal_drawer` | View > Show Terminal Drawer |
| `toggle_diff_inspector` | View > Show Diff Inspector |
| `toggle_active_pane_border` | View > Show Active Pane Border |
| `zoom_split` | View > Zoom Split |
| `toggle_floating_panes` | View > Show Floating Panes |
| `new_floating_pane` | View > New Floating Pane |
| `float_pane` | View > Float Pane |
| `move_pane_to_left_edge` | View > Move Pane to Edge > Left Edge |
| `move_pane_to_right_edge` | View > Move Pane to Edge > Right Edge |
| `move_pane_to_top_edge` | View > Move Pane to Edge > Top Edge |
| `move_pane_to_bottom_edge` | View > Move Pane to Edge > Bottom Edge |
| `minimize_floating_pane` | View > Minimize Floating Pane |
| `float_pane_to_tab` | View > Move Floating Pane to New Tab |
| `equalize_splits` | View > Equalize Splits |
| `focus_left` | View > Select Split Left |
| `focus_right` | View > Select Split Right |
| `focus_up` | View > Select Split Above |
| `focus_down` | View > Select Split Below |
| `resize_left` | View > Move Divider Left |
| `resize_right` | View > Move Divider Right |
| `resize_up` | View > Move Divider Up |
| `resize_down` | View > Move Divider Down |
| `move_pane_left` | View > Move Pane Left |
| `move_pane_right` | View > Move Pane Right |
| `move_pane_up` | View > Move Pane Up |
| `move_pane_down` | View > Move Pane Down |
| `toggle_fullscreen` | View > Toggle Full Screen |
| `minimize` | Window > Minimize |
| `maximize` | Window > Zoom |
| `previous_tab` | Window > Show Previous Tab |
| `next_tab` | Window > Show Next Tab |
| `tab_back` | Window > Back |
| `tab_forward` | Window > Forward |
| `select_tab_1` | Window > Select Tab 1 |
| `select_tab_2` | Window > Select Tab 2 |
| `select_tab_3` | Window > Select Tab 3 |
| `select_tab_4` | Window > Select Tab 4 |
| `select_tab_5` | Window > Select Tab 5 |
| `select_tab_6` | Window > Select Tab 6 |
| `select_tab_7` | Window > Select Tab 7 |
| `select_tab_8` | Window > Select Tab 8 |
| `select_last_tab` | Window > Select Last Tab |
| `move_tab_to_new_window` | Window > Move Tab to New Window |
| `move_tab_to_new_workspace` | Window > Move Tab to New Workspace |
| `merge_all_windows` | Window > Merge All Windows |
| `toggle_mute_tab` | Window > Mute Tab |
| `mark_tab_unread` | Window > Mark Tab as Unread |
| `toggle_pin_tab` | Window > Pin Tab |
| `quick_terminal` | Window > Quick Terminal |
| `bring_all_to_front` | Window > Bring All to Front |
| `open_config_file` | Help > Open Configuration File |

### Multi-key sequences and modal keymaps

Bindings in `[keybindings]` also support multi-key sequences joined by `>` (up
to 4 steps) and modal keymaps:

```toml
[keybindings]
"ctrl+a>c" = "new_tab"
"ctrl+a>d" = "split_down"
"ctrl+a>r" = "mode:resize"
```

- After the first chord in a sequence, or while a mode is active, Thurm shows
  the pending-key HUD. It is an overlay that lists the next keys and their
  actions. A pending sequence times out after 1.5 seconds. **Esc** cancels it
  or exits an active mode.
- Bind a key to `mode:<name>` to enter a mode that a plugin registered with
  `thurm.mode`, or to `mode:exit` to leave it. See
  [Plugins and scripting](/plugins/).
- When the configuration loads, Thurm reports exact collisions and
  prefix-shadowing conflicts between the Default, Config, and Lua layers.
  **Thurm > Settings… > Keys** highlights them, and you can record shortcuts
  there with the Shortcut Recorder.

## Commands

A `[[commands]]` entry adds a command of your own to the command palette, and
can bind it to a key. On macOS it is also in **Shell > Commands**.

```toml
[[commands]]
name = "Dev layout"
exec = ["~/bin/dev-layout", "--branch", "main"]
key = "cmd+shift+l"
```

The daemon runs `exec` in the focused pane's directory, through your login
shell, so your `PATH` applies. `THURM_PANE_ID` names that pane and
`THURM_SOCKET` names the daemon, so the command can drive Thurm with the CLI:

```sh
#!/bin/sh
# ~/bin/dev-layout: an editor, a dev server beside it, and an agent below.
thurm split --dir right -- npm run dev
thurm split --dir down -- claude
```

`key` uses the same chord syntax as `[keybindings]`, and takes the combination
from any built-in action. A command that fails shows as a notification with the
end of its error output. Commands run on this machine's daemon. For a pane on a
remote host, they run without `THURM_PANE_ID`.

## Event hooks

An `[[on]]` entry runs a command when something happens in a pane, even while
no Thurm window is open:

```toml
[[on]]
event = "agent_finished"
exec = ["~/bin/agent-done"]

[[on]]
event = "command_finished"
exec = ["~/bin/log-command"]
min_secs = 60
```

| Event | When |
|---|---|
| `agent_working`, `agent_waiting`, `agent_blocked`, `agent_finished`, `agent_failed`, `agent_idle` | An agent enters that state, as in `[notifications]` |
| `command_finished` | A command at the shell prompt finishes (needs shell integration). `min_secs` skips shorter ones |
| `pane_exited` | A pane's process exits |

The command reads the event as one line of JSON on standard input. It has
`event`, and `pane` in the form `thurm info --json` shows. For
`command_finished` it also has `exit_code`, `duration_secs` and `command`. For
`pane_exited` it also has `exit_code`. Thurm also sets `THURM_EVENT`,
`THURM_PANE_ID` and `THURM_SOCKET`.

```sh
#!/bin/sh
# ~/bin/agent-done: tell a webhook which repository's agent finished.
jq -c '{text: "\(.pane.agent.name) finished in \(.pane.cwd)"}' |
  curl -s -H 'Content-Type: application/json' -d @- "$WEBHOOK_URL"
```

An entry with an unknown event or no `exec` is skipped with a warning, and the
rest of the file still loads. The daemon writes failures to its log.

To do more than run a command, use `init.lua` or a plugin. Examples are actions
that take arguments, ask you to pick something, open panes, or keep state
between events. See [Plugins and scripting](/plugins/). A `[[commands]]` entry
is an action there too.

## Plugins

`[plugins]` turns plugins on or off, lists the ones not to start, and holds
each plugin's own settings. See [Plugins and scripting](/plugins/#plugins).

```toml
[plugins]
enabled = true
disabled = ["watcher"]

[plugins.settings]
git-tools = { remote = "origin" }
```

## AI backends

Set `ai.enabled = true` to enable optional AI features for agent tab titles,
waiting detection, notification summaries, and command explanations (**Edit >
Explain Last Command** or `thurm explain`). Thurm does not call the model while
a password prompt is active, and it removes configured API keys from prompts.

Choose a backend with `ai.provider`:

- `"apple"` (default): uses the on-device Apple Intelligence model (requires
  macOS 26 or later, Apple silicon, and Apple Intelligence enabled in System
  Settings). Processing stays on the Mac.
- `"ollama"`: a local or remote Ollama `/api/chat` API. The default `endpoint`
  is `http://127.0.0.1:11434`.
- `"mlx"`: a local or remote MLX-LM `/v1/chat/completions` API. The default
  `endpoint` is `http://127.0.0.1:8080`.
- `"openai_compatible"`: any OpenAI-compatible `/v1/chat/completions` endpoint
  (`endpoint` is required).

For HTTP providers, set `model`, `timeout_secs` (`1..=120`, default `30`), and an
API key with `api_key_env`, which is preferred over an inline `api_key`. By
default, `allow_remote_send = false` restricts HTTP providers to loopback
addresses. To send terminal or agent text to a non-loopback endpoint, you need
both an `https://` URL and `allow_remote_send = true`.

The `titles`, `status`, `notifications`, and `explain` settings turn individual
features on or off. Agent status inference (`status`) applies to
agents without hooks.

## Updates

Release builds use these defaults:

```toml
[updates]
channel = "auto"
check_automatically = true
download_automatically = false
quiet_update_relaunch = false
```

`auto` follows the installed build: a Tip build receives Tip updates, and a
Release build receives tagged releases. Set `channel` to `release` or `tip`
to keep a fixed channel. Tip receives only Tip builds; each release reaches it
as the next Tip build.

**Thurm > Update Channel** writes the same setting as the CLI:

```sh
thurm set updates.channel tip
thurm set updates.check_automatically true
thurm set updates.download_automatically true
thurm set updates.quiet_update_relaunch true
```

Thurm checks for updates about once an hour. A background check does not
open a window. When it finds an update, an **Update available** badge appears
in the bottom-right corner of each window. Click the badge to read the release
notes and install. **Thurm > Check for Updates…** shows the result right away.

With automatic downloads, Thurm installs an update when it quits. If
`quiet_update_relaunch = true`, it also relaunches quietly when it is idle in
the background. Use
`thurm set updates.channel auto` to follow the installed build again.
These settings require a build with an update feed and public signing key.
They do not enable updates for a local build that has neither.
