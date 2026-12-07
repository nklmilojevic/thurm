---
title: Neovim in panes
description: Run Neovim with each of its windows in a Thurm pane.
---

`thurm-nvim` runs Neovim with each window in its own Thurm pane. One Neovim runs
behind all the panes, so buffers, registers, undo history, and language servers
are shared.

```sh
thurm-nvim src/main.rs
```

Run it in a Thurm pane. It passes its arguments to `nvim`, and it uses your usual
Neovim configuration and plugins.

- **Splits and `Cmd+D` delegation:** `:split` and `:vsplit` open a Thurm split
  where Neovim places the new window. By default
  (`programs.nvim_split_delegation = true`), **Cmd+D** and **Cmd+Shift+D** in a
  `thurm-nvim` pane also delegate to Neovim so the new split is a Neovim window
  instead of a shell pane. Set `programs.nvim_split_delegation = false` in
  `config.toml` if you prefer Cmd+D to open a shell split.
- **Tab pages:** Neovim tab pages map to Thurm tabs (`:tabnew`, `:tabclose`,
  `:tabonly`, and `<C-w>T`). Clicking a pane or switching Thurm tabs makes its
  Neovim window and tab current.
- **`<C-w>` layout sync:** In tiled windows, `<C-w>` drives Thurm's panes
  directly:
  - Focus: `<C-w>h/j/k/l` (and `<C-w><C-h/j/k/l>`, arrow keys)
  - Move to edge: `<C-w>H/J/K/L`
  - Resize: `<C-w>|` and `<C-w>_` (and `<C-w><C-_>`)
  - Swap and rotate: `<C-w>x` (`<C-w><C-x>`), `<C-w>r` (`<C-w><C-r>`), `<C-w>R`
  - Equalize: `<C-w>=`
  - Move to a new tab: `<C-w>T`
  Inside floating windows, `<C-w>` keeps its native Neovim behavior.
- **Opening files from Thurm inspectors:** From the
  [Diff inspector](/agents/#diff-inspector), [Agent chat](/agents/#agent-chat),
  or terminal path actions, **Open in Neovim Split** and **Open in Neovim Tab**
  dispatch the daemon's `NvimOpen` / `NvimSplit` RPCs to open the file (at its
  target line) inside the active `thurm-nvim` session. (These are context/inspector
  daemon RPCs, distinct from `thurm://` external URL scheme routes.)
- **Closing windows:** Closing a pane closes its window while keeping unsaved
  changes in the buffer. `:q` in the last window quits Neovim, and `:qa` closes
  every pane; the pane you started from returns to your shell.
- **Pickers and popups:** Pickers open as floating cards over the pane you were
  in: type in them as usual. A card follows its picker and closes with it, and
  closing the card closes the picker. This works for pickers built as one box of
  windows (Snacks, fzf-lua, mini.pick). For pickers made of separate windows,
  like Telescope, only the window with the focus moves into the card. Popups that
  never take the focus (the completion menu, a command-line popup, notifications)
  stay drawn inside the pane.
- **Statusline and messages:** Each pane draws its window's statusline. The
  command line and messages appear at the bottom of the current window's pane,
  or in your plugin's popup if you use one.

`thurm-nvim` ships with the app. **Thurm › Integrations › Install Command-Line
Tool** links it into `~/.local/bin` next to `thurm`. Without that link, run it by
its full path; inside a Thurm pane `$THURM_BIN_DIR` holds that directory:

```sh
"$THURM_BIN_DIR/thurm-nvim" src/main.rs
```

On Linux it is in the release archive next to `thurm` and `thurmd`. Set
`THURM_NVIM` to run a different `nvim` binary.

## Limitations

- Plugins that arrange windows internally (sidebars, layout managers) don't get
  the placement they expect.
- Long messages still show the "Press ENTER" prompt.
