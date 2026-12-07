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

Create the parent directory if needed. Edit the file, then run `thurm reload`
or press Cmd+Shift+,. Cmd+, opens the
configuration file.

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
| `font` | Family, size, ligatures, spacing, fallback fonts, and symbols |
| `window` | Padding, opacity, blur, initial size, tabs, and pane appearance |
| `cursor` | Shape, blink, and thickness |
| `colors` | Theme and individual colors |
| `terminal` | Shell, scrollback, protocols, selection, and shell integration |
| `terminal.env` | Environment variables for shell processes |
| `session` | Saved sessions, quit behavior, program resume (OSC 7577), and agent resume |
| `security` | Secure input and paste confirmation |
| `notifications` | Agent, command, program, and bell notifications |
| `agents` | Detection, launch presets, and custom definitions |
| `ai` | Optional on-device features |
| `updates` | Update channel, background checks, and automatic downloads |
| `keybindings` | Key combinations mapped to action names |
| `commands` | Your own commands, in the command palette and on keys |
| `on` | Commands the daemon runs when something happens in a pane |

Shell and environment changes apply to new processes. They do not change the
environment of shells that are already running.

## Search workspaces, tabs, panes, and agents

Press **Cmd+P** or select **Shell > Go to Anything…** to open one search picker.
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

`[keybindings]` maps a key combination to an action, the name of a menu item
below. The action keeps its own shortcut, but the menu shows yours, and no other
action has the combination any more. Map a combination to `none` to remove it.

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
`grave`, `left_bracket` and `right_bracket`. A combination that cannot be read,
or an unknown action, shows a warning when the configuration loads and leaves
the defaults alone.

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
| `go_to_anything` | Shell > Go to Anything… |
| `agent_wall` | Shell > Agent Wall |
| `rename_workspace` | Shell > Rename Workspace… |
| `close_workspace` | Shell > Close Workspace… |
| `split_right` | Shell > Split Right |
| `split_down` | Shell > Split Down |
| `new_browser` | Shell > New Browser Preview… |
| `browser_pick_element` | Shell > Pick Browser Element |
| `copy_pane_id` | Shell > Copy Pane ID |
| `export_replay` | Shell > Export Session Replay… |
| `command_palette` | Shell > Command Palette… |
| `processes` | Shell > Processes & Ports… |
| `forward_port` | Shell > Forward Port… |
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

## Commands

A `[[commands]]` entry adds a command of your own to the command palette, and
optionally to a key. On macOS it is also in **Shell > Commands**.

```toml
[[commands]]
name = "Dev layout"
exec = ["~/bin/dev-layout", "--branch", "main"]
key = "cmd+shift+l"
```

The daemon runs `exec` through your login shell, so your `PATH` applies, in the
focused pane's directory. `THURM_PANE_ID` names that pane and `THURM_SOCKET` the
daemon, so the command can drive Thurm with the CLI:

```sh
#!/bin/sh
# ~/bin/dev-layout: an editor, a dev server beside it, and an agent below.
thurm split --dir right -- npm run dev
thurm split --dir down -- claude
```

`key` uses the same chord syntax as `[keybindings]`, and takes the combination
from any built-in action. A command that fails shows as a notification with the
end of its error output. Commands run on this machine's daemon; for a pane on a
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

The command gets the event as one line of JSON on standard input: `event`, the
`pane` as `thurm info --json` shows it, and for `command_finished` the
`exit_code`, `duration_secs` and `command`, for `pane_exited` the `exit_code`.
`THURM_EVENT`, `THURM_PANE_ID` and `THURM_SOCKET` are set too.

```sh
#!/bin/sh
# ~/bin/agent-done: tell a webhook which repository's agent finished.
jq -c '{text: "\(.pane.agent.name) finished in \(.pane.cwd)"}' |
  curl -s -H 'Content-Type: application/json' -d @- "$WEBHOOK_URL"
```

An entry with an unknown event or no `exec` is skipped with a warning, and the
rest of the file still loads. Failures are written to the daemon's log.

For more than running a command (actions that take arguments, ask you to pick
something, open panes, or keep state between events), use `init.lua` or a
plugin: see [Plugins and scripting](/plugins/). A `[[commands]]` entry is an
action there too.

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

## On-device AI

Set `ai.enabled = true` to enable the optional Apple Intelligence model.
This needs macOS 26 or later, Apple silicon, and Apple Intelligence enabled in
System Settings. Model processing stays on the Mac. Thurm skips model use while
a password prompt is active.

The `titles`, `status`, `notifications`, and `explain` settings let you disable
individual features. Use **Edit > Explain Last Command** or `thurm explain` to
explain the last finished command. Agent status inference applies to agents
without hooks.

## Updates

Release builds use these defaults:

```toml
[updates]
channel = "auto"
check_automatically = true
download_automatically = false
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
```

Thurm checks for updates about once an hour. A background check does not
open a window. When it finds an update, an **Update available** badge appears
in the bottom-right corner of each window. Click the badge to read the release
notes and install. **Thurm > Check for Updates…** shows the result right away.

Automatic downloads install updates when Thurm quits. Use
`thurm set updates.channel auto` to follow the installed build again.
These settings require a build with an update feed and public signing key.
They do not enable updates for a local build that has neither.
