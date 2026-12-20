---
title: Use Thurm
---

## Tabs, windows, and split panes

Each pane has its own process and terminal state. A tab can contain several
panes, and you can open multiple windows or use workspaces to keep groups of
tabs separate.

| Action | Shortcut |
| --- | --- |
| New tab / workspace | Cmd+T / Cmd+N |
| Close pane / tab / undo close | Cmd+W / Cmd+Shift+W / Cmd+Shift+T |
| Select tab 1 through 8 / last tab | Cmd+1 through Cmd+8 / Cmd+9 |
| Previous / next tab | Cmd+Shift+[ / Cmd+Shift+] |
| Back / forward through the tabs visited | Cmd+[ / Cmd+] |
| Split right / down | Cmd+D / Cmd+Shift+D |
| Move focus between panes | Cmd+Option+Arrow |
| Move or swap a pane with the mouse / keyboard | Drag header handle or Cmd+Option+drag / Cmd+Control+Shift+Arrow |
| Move a divider | Cmd+Control+Arrow |
| Equalize split sizes | Cmd+Control+= |
| Zoom the current pane | Cmd+Shift+Return |
| Show / hide floating panes | Cmd+Option+Return |
| New browser preview | Cmd+Shift+B |
| Go to Anything… | Cmd+P |
| Command palette | Cmd+Shift+P |
| Insert path | Cmd+Option+P |
| Workspace switcher / agent switcher | Cmd+Shift+O / Cmd+Shift+A |
| New agent task / attention inbox / agent wall | Cmd+Shift+K / Cmd+Shift+I / Cmd+Control+A |
| Hide or show sidebar / tabs in sidebar | Cmd+B / Cmd+Control+S |
| Show or hide agent chat / todo / diff inspector | Cmd+Shift+M / Cmd+Option+B / Cmd+Option+G |

Menu items named on this page, such as **Thurm › Remotes…**, are in the menu bar
and in the command palette.

A floating pane is a card above the tab's splits. If the tab has no floating
pane, Cmd+Option+Return opens a new shell as one. Otherwise it hides the tab's
floating panes or shows them again. Programs in hidden floating panes keep
running. **View › New Floating Pane** adds another floating pane. **View › Float
Pane** moves the current pane out of the splits, but the last pane of the splits
stays. Drag a card's header to move it, drag its edges to resize it, and
double-click the header to zoom it. To put a card back in the splits, use
**View › Dock Pane**. You can also hold Cmd while you drag its header over a pane,
and drop it on the side where it should go. Esc cancels the drag.

Hover a split pane's header to reveal the drag handle to the left of its path,
or hold Cmd+Option and drag inside the pane even when pane headers are hidden.
Drop over the left, right, top, or bottom edge of another pane to split that
pane on that side. Drop over the center of another pane to swap the two panes.
With Cmd+Option+drag, dropping near an outer edge of the tab gives the pane
that half of the tab. The drop preview shows the new position or swap target,
and running programs stay alive. Esc, right-click, or dropping outside a valid
target cancels the drag. A click without a drag does not change the layout. A
Cmd+Option click on a file's path opens the file in Quick Look. A split pane
can move only if another split pane remains.

You can also drag a floating card's header to an edge of the tab to dock it
there. Normal titlebar dragging and double-clicking keep their window actions.
**View › Move Pane to Edge** moves the current pane to an edge from the keyboard.

The minimize button in a card's header, or **View › Minimize Floating Pane**,
replaces the card with a chip in the bottom right of the tab. The card's program
keeps running, and the chip shows its agent's status. Chips stay in one row. Use
the **+N** menu to restore cards whose chips do not fit. Chips stay on screen
while floating panes are hidden. Click a chip to bring the card back where it was.
Focusing the pane another way also brings it back, for example from the agent
wall, a notification, or `thurm
focus`.

Drag a chip to put it anywhere in the tab. It stays there, also after a restart,
until you drop it back on the row of chips. Drop it on the sidebar, between two
rows, to make the pane a tab of its own there. Esc cancels the drag.
`thurm new-float --minimized -- CMD` starts a command in a card that is already
minimized. `thurm float --minimize` minimizes an existing pane from the command
line, and `--restore` restores it.

Drag a tab's row from the sidebar onto the terminal area to float that tab as a
card in the tab you're looking at. Its programs keep running, and its own floating
panes move with it. Only a tab with one pane in its splits can float, and only
into a tab of the same window and host. **View › Float Tab Here**, or **Float Tab
Here** in a sidebar row's menu, does the same. To turn a card into a tab, drag its
header onto the sidebar and drop it between two rows, or use
**View › Move Floating Pane to New Tab**. Esc cancels either drag.

**Window › Back** returns to the tab you were on before, as in a browser.
**Window › Forward** goes forward again after a Back. The history covers every
workspace. Going back to a tab of a hidden workspace switches the window to that
workspace. If you pick a tab any other way after a Back, the tabs ahead of it are
dropped from the history. Back and Forward skip closed tabs. The quick terminal
and the agent wall are not part of the history. The mouse's back and forward
buttons do the same, also while a program uses the mouse. Set
`window.mouse_navigation_buttons = false` to send them to the program instead.

Closing a pane stops its process, unless the pane was closed with undo quarantine.
**Shell > Undo Close** (**Cmd+Shift+T**) restores recently closed panes and tabs
while their quarantine TTL is active. On the CLI, use `thurm close --undoable` and
`thurm undo-close`. Quitting the app keeps processes running by default. See
[Sessions](/sessions/).

To move a tab into its own window, use **Window > Move Tab to New Window** or drag
the tab out of the tab bar or sidebar. **Window > Merge All Windows** combines the
windows into one. **Window > Mute Tab** turns off a tab's badges and
notifications. **Window > Mark Tab as Unread** marks a tab for follow-up.

## Insert a path

Choose **Edit > Insert Path…**, press **Cmd+Option+P**, or use **Insert Path** in
the command palette or terminal context menu. Search starts in the terminal's
working folder. An empty search lists that folder and recent selections.
Type a name to search its subfolders, or use a path such as `../`, `src/`,
`~/`, or `/tmp/`. Type a leading dot to include hidden names.

Use the arrow keys to select a path. **Return** inserts it as one shell word
with the required escapes and a space. It does not send Enter to the terminal.
**Tab** opens the selected folder in the picker. **Esc** closes the picker.
Recent selections are kept for each host and working folder.

In a remote workspace, the search runs on the remote host. For a terminal running
a separate `ssh` or `mosh` command, use a Thurm remote workspace instead. Update
Thurm on an older host if the picker asks for it. Large searches stop at a limit.
When the picker shows that more paths exist, add a folder or a more specific name.
Paths with control characters cannot be inserted.

## Workspaces and sidebar

A workspace is a named set of tabs. The window shows one workspace at a time. Use
the workspace switcher to change it. Shells in hidden workspaces continue to run.
A tab can open for another workspace, such as with `thurm launch` on a remote host
while the window shows a local workspace. That tab goes to its workspace in the
background, and the window says where. **Move Tab to New Workspace**, or dragging
a tab out of the tab bar, moves a tab into a new workspace. **Move Tab to
Workspace** moves it into an existing workspace on the same host. It is in the
Window menu, the command palette, and a sidebar tab's context menu. The tab's
splits and programs move with it. When you move a workspace's last tab, the window
shows the workspace the tab moved to, and the empty workspace closes.

By default, tabs show in a sidebar grouped by repository. To use native tabs in the
titlebar:

```sh
thurm set window.tab_style native
```

Use `thurm set window.tab_style sidebar` to return to the sidebar.

The View menu changes what the sidebar lists, as do the settings below:

- **Group Tabs by Repository** (`window.sidebar_group_by_repo`, on by default).
  When it is off, the tabs form one list in tab order.
- **Tabs from All Workspaces** (`window.sidebar_all_workspaces`). Every workspace's
  tabs show under a header for the workspace. Click a tab of another workspace to
  switch to it. Drag a tab onto another workspace to move it there.
- **Tabs by Host** (`window.sidebar_by_host`, or the hosts button at the top right of the
  sidebar). Every host's tabs show under a header for the host, with **This Mac** first
  and then each remote host. A host's workspaces show under it. A host with only one
  workspace shows no header for that workspace. Click a tab on another host to switch
  to it. The list does not change. A host that is not connected shows its state. A
  connected host without a workspace offers **New Workspace on** the host. The top of
  the sidebar then names what is listed and opens the choices: **All Hosts**, one host
  (`window.sidebar_host`, `local` for this Mac or the remote's name), or the list as
  it was.
- **Only Active Tabs** (`window.sidebar_active_only`, or the filter button next to
  the sidebar button in the titlebar). The sidebar lists activity by status:
  **Needs input**, **Failed**, **Done** and **Working**. Each agent that isn't idle gets
  its own row, from any window or workspace, so you can reach an agent in another split
  or workspace with one click. Each row shows what the agent is doing and when it last
  reported. An agent keeps its place within its status. Under **Tabs**, the sidebar
  lists the tabs with a program that reports progress. It also lists the selected tab
  when its focused pane has no agent row. In this list, dragging rows does not reorder
  tabs.
- **Compact Tabs** (`window.sidebar_compact`). Sidebar rows take one line and show only
  the icon and title, without the branch or directory line. Long titles fade out at the
  right edge. Hovering a tab still shows its full details.
- **Usage Limits in Sidebar** (**View > Usage Limits in Sidebar** for **Claude Code**,
  **Codex**, and **Antigravity**, with `window.sidebar_usage_claude`,
  `window.sidebar_usage_codex`, `window.sidebar_usage_agy`). A strip at the bottom of
  the sidebar shows a quota badge for each provider. Hover over or click a badge to
  open a card with quota bars for each quota window, reset countdowns, and Antigravity
  model groups. The card does not take focus from the terminal.

To keep a tab visible whichever workspace the sidebar shows, right-click it and
choose **Pin Tab**, or use **Window > Pin Tab**. Pinned tabs show under **Pinned**
at the top of the sidebar, in every workspace, and not again in their own group.
Click one from another workspace to switch to it. **Only Active Tabs** never hides
a pinned tab. Pins are kept across restarts.

When the sidebar is hidden, the filter button beside its toggle becomes **+** (New Tab).
Showing the sidebar restores the filter button, and the filter keeps its setting.

## Text, search, and navigation

| Action | Shortcut |
| --- | --- |
| Copy / paste / select all | Cmd+C / Cmd+V / Cmd+A |
| Enter Vim Copy Mode | Cmd+Shift+C |
| Find text in scrollback | Cmd+F |
| Find next / previous | Cmd+G / Cmd+Shift+G |
| Jump to previous / next command block | Cmd+Shift+Up / Cmd+Shift+Down |
| Copy command output / fold block / pin output | Cmd+Shift+Y / Cmd+Shift+L / Cmd+Option+Y |
| Send command failure to agent… | Cmd+Shift+E |
| Clear screen / scrollback | Cmd+K / Cmd+Option+K |
| Delete to line start / go to line start / end | Cmd+Backspace / Cmd+Left / Cmd+Right |
| Increase / decrease / reset font size | Cmd++ / Cmd+- / Cmd+0 |
| Open a URL | Cmd+click |
| Preview a file | Cmd+Option+click its path, or right-click it and select Quick Look |
| Open Settings… / reload configuration | Cmd+, / Cmd+Shift+, |
| Secure Keyboard Entry | Cmd+Option+I |
| Full screen | Cmd+Control+F |
| Quit | Cmd+Q |

**Help > Open Configuration File** opens `config.toml` in your editor. The menu
bar and command palette also have **Edit > Insert Files…**,
**Edit > Insert Photos…**, and **Edit > Explain Last Command**. Explain Last
Command requires `ai.enabled = true`.

Change any shortcut in the `[keybindings]` table of the configuration, or in
**Thurm > Settings… > Keys**. Each entry maps a key combination, or a
`>`-separated sequence, to an action name. Map it to `none` to remove the
shortcut. See [Key bindings](/configuration/#key-bindings) for the action names.

Shell integration adds prompt marks and working directory tracking for zsh,
bash, and fish. It also supports completion choices at a shell prompt. Use
`thurm scroll prev-prompt` or `thurm scroll next-prompt` to move between marks.

On Mac, **Quick Look**, or a Cmd+Option+click on a path, opens a native preview
panel for images, PDFs, and other files that macOS can preview. Press Escape to
close the panel. If macOS has no preview provider for the file type, the panel
shows basic file information.

Use an absolute path, a `~/` path, a relative path such as `./report.pdf`, or a
`file://` link. Filenames with an extension, such as `report.pdf`, also work.
Put paths with spaces in quotes or use shell escapes. A path must fit on one
terminal row. OSC 8 file links can span rows. A `:line` or `:line:column` suffix
is removed only if the full filename does not exist. This rule also applies to
validated local file URLs. References such as `server:report.pdf` are remote
paths, even if a local file has that name. To preview that local file, use
`./server:report.pdf`, an absolute path, or a local file URL. Numeric suffixes
such as `report.pdf:42` keep the full filename check.

Relative paths use the clicked pane's current reported directory when the menu
opens. Old output does not keep the directory it was printed in. Use an absolute
path if the pane has since changed directory or its directory is unknown.
In a remote pane, Quick Look fetches the file from the host first. See
[Remote hosts](/remote/#files). Quick Look does not work with hosts running an
older Thurm, or with file links to other hosts from this Mac's panes. Copy the
file to this Mac first. Missing files, unreadable files, folders, and special files
show a message. In programs that use the mouse, hold Shift when you right-click
to open the Thurm context menu. Cmd+Option+click works there without Shift.

Completion choices for a command come from a spec named `<command>.json`. Thurm
reads it from `~/.config/thurm/completions` first, then from the specs bundled with
the app. A spec can list subcommands, options and values, or tell Thurm to ask the
program itself at each Tab, so the choices match the installed version:

```json
{ "dynamic": { "protocol": "cobra" } }
```

Use `cobra` for Go programs built with Cobra (they answer `__complete`). Use
`{ "protocol": "clap", "env": "PROG_COMPLETE" }` for Rust programs that support
clap's dynamic completion through that environment variable. If the program can't
answer, Thurm uses the rest of the spec.

## Input and notifications

The Option key is not Alt by default. If your shell tools need Alt key
combinations, set `window.option_as_alt` to `left`, `right`, `both`, or
`automatic`. The last one sends Alt for shell and navigation keys, and keeps
international Option symbols and dead keys.

Thurm can enable Secure Keyboard Entry when it detects a password prompt.
It turns Secure Keyboard Entry off when the app is not in front. It can also ask
before a paste with multiple lines when the program does not use bracketed paste
mode.

Drop files on a pane to insert their paths, quoted for the shell and separated
by spaces. A pasted or dropped image is saved to a file first. In a remote pane,
Thurm copies files to the host once you confirm them, and inserts their paths on
the host. This applies to dropped files, and to files copied in Finder and sent
with **Send Copied Files** in the pane's context menu. See
[Remote hosts](/remote/#files).

Allow notifications in macOS System Settings to receive agent and command
notifications. By default, command notifications apply to commands that take at
least 15 seconds and finish in a pane without focus.

## Command blocks and Copy Mode

With shell integration enabled (`OSC 133` or `OSC 633`), Thurm tracks where
prompts and commands start and end, as command blocks:

- By default, the sticky command header shows at the top of the pane only when you
  scroll up into scrollback, not at the live bottom
  (`terminal.command_blocks_sticky_header = "scrollback"`, or `"always"` or
  `"off"`). The gutter rail on the left defaults to `"quiet"`
  (`terminal.command_blocks_gutter = "quiet"`, or `"always"` or `"off"`). In that
  mode it shows only for failed, folded, or hovered blocks. Finished prompt rows
  show duration and exit-code badges (`terminal.command_blocks_badges = true`).
  Keyboard shortcuts and right-click block actions work in all display modes.
- Jump between blocks (**Cmd+Shift+Up** / **Cmd+Shift+Down**), fold or unfold a
  block's output (**Cmd+Shift+L**), copy a command's output (**Cmd+Shift+Y**), or
  pin output into a floating card (**Cmd+Option+Y**).
- **Send Failure to Agent…** (**Cmd+Shift+E**) sends a failed command's context
  and output to a coding agent.
- Finished commands that match a command lens offer a **Native** / **Raw** toggle
  in the sticky command header and a **Show Native View** action in the block's
  context menu. To turn lenses off globally, set `terminal.command_lenses = false`;
  to turn off specific lenses, list their IDs in `terminal.disabled_lenses`
  (for example `["files.ls", "search.rg"]`).

Press **Cmd+Shift+C** (**Edit > Enter Copy Mode**) to move through scrollback and
copy text with the keyboard:

- Move with `h/j/k/l` or arrow keys, `w/W/b/B/e/E`, `0`/`^`/`$`, `g g` / `G`,
  `H`/`M`/`L`, `f`/`F`/`t`/`T`/`;`/`,`, and `Ctrl-u`/`Ctrl-d`/`Ctrl-b`/`Ctrl-f`.
- Search forward with `/` or backward with `?`. Regex matches update as you type.
  Press `n` or `N` to step through matches.
- Select with `v` (character), `V` (line), or `Ctrl-v` (rectangular block). Press
  `o` to swap ends, and `y` or **Return** to yank, or `Y` to yank to the end of the
  line. Concealed SGR 8 cells are blanked. Press `q`, **Esc**, or `Ctrl-c` to exit.

## Browser preview

Press **Cmd+Shift+B** (**Shell > New Browser Preview…**) to open a browser
preview, an embedded `WKWebView`, in a split, floating card, minimized chip, or
tab. It accepts `http://` and `https://` URLs.

- When you open `http://localhost:...` from a remote host, Thurm sets up a local
  port forward to it.
- The toolbar popover shows captured console logs and `fetch`/`XHR` requests.
  Choose **Shell > Pick Browser Element** to select an element on the page and
  send its selector and details to a terminal or agent.
- Scripts and agents can control browser previews with `thurm browser` on the CLI
  or `thurm.browser.*` in Lua plugins.

## Settings, themes, visuals, and diagnostics

- The native Settings window (**Cmd+,**, **Thurm > Settings…**) searches all
  options and shows whether each setting comes from `Default`, `config.toml`, or
  `settings.toml`. In it you can record shortcuts in **Keys**, manage WireGuard
  profiles, and edit `[agents.policy]` rules.
- **View > Theme > Browse Themes…** lists the built-in themes. The
  **Theme Tweaker** edits the core colors and the 16 ANSI color slots live, with
  undo history, and saves custom themes. Open it from **Settings > Appearance** or
  with **Customize Theme** in the command palette.
- Thurm has these visual settings: smooth row reflow on resize
  (`terminal.smooth_resize`), animated cursor trail shaders (`cursor.shader`
  presets, custom GLSL with `cursor.shader_custom_path`, and minimum horizontal
  jump threshold `cursor.shader_min_distance`), a pulse on copied text
  (`terminal.copy_pulse`), rounded selection corners
  (`terminal.selection_corner_radius`), linear glyph blending
  (`colors.linear_blending`), and padding filled with the edge color
  (`window.padding_extend`, `window.program_header_color`).
- **Help > Diagnostics…** opens the Diagnostics Inspector with live API & Events,
  Network, GPU, and Sync telemetry. **Help > Copy Debug Info** copies a sanitized
  diagnostics summary.
- Set `window.app_icon_visibility` to `dock_only`, `dock_and_menu_bar`, or
  `menu_bar_only`. The Dock menu and the menu bar extra both list active agents by
  urgency: permission prompts, needs input, failed, working, then unread or
  finished. Click an agent to go to it.

## URL schemes and macOS integrations

- `terminal.custom_url_schemes` (`"ask"`, `"always"`, or `"never"`) and
  `terminal.trusted_url_schemes` control what a click on a custom-scheme link in
  terminal output does. Thurm always blocks dangerous schemes such as
  `javascript:`, `file:`, and `applescript:`. Network and remote-shell schemes,
  such as `ssh:`, `smb:`, `vnc:`, and `rdp:`, always prompt or are denied. They
  never open on their own.
- Other apps can open `thurm://` URLs: `thurm://open?path=…`,
  `thurm://split?path=…&direction=right|down`, `thurm://new-workspace?path=…`,
  `thurm://settings`, `thurm://workspace/<name>`, `thurm://session?pane=42`, and
  `thurm://session?host=devbox&pane=7`. Hand-written links can omit `uid=…`,
  but then they follow the pane number even if it is reused. **Shell > Copy
  Session Link** always includes a session identity and requires a daemon that
  supports it. Opening the link neither shares the pane nor starts a remote
  connection. Thurm rejects unknown parameters.
- Enable **New Thurm Tab at Folder** and **New Thurm Window at Folder** in the
  macOS Finder Services, or drop a folder or file onto the Dock icon, or run
  `open -a Thurm`, to open a shell there.
- Thurm adds these actions to Shortcuts (App Intents): **Open Folder in Thurm**,
  **Switch Thurm Workspace**, **Connect to Remote Host in Thurm**,
  **Focus Thurm Pane**, and **Run Thurm Action**.
- AppleScript can control `terminal window`, `workspace`, `pane`, and
  `remote host` objects with `new terminal`, `split pane`, `focus pane`,
  `send text`, `switch workspace`, and `perform action`.
- Continuity Handoff passes the active pane (`com.thurm.view-pane`) between your
  Mac and your iPhone or iPad.
