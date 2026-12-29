---
title: Neovim in panes
description: Run Neovim with each of its windows in a Thurm pane.
---

`thurm-nvim` runs Neovim with each window in its own Thurm pane. One Neovim process
runs behind all the panes, so the panes share buffers, registers, undo history, and
language servers.

```sh
thurm-nvim src/main.rs
```

Run it in a Thurm pane. It passes its arguments to `nvim`, and it uses your usual
Neovim configuration and plugins.

- **Splits and `Cmd+D` delegation:** `:split` and `:vsplit` open a Thurm split
  where Neovim places the new window. The default is
  `programs.nvim_split_delegation = true`. With it, **Cmd+D** and **Cmd+Shift+D** in a
  `thurm-nvim` pane also go to Neovim, so the new split is a Neovim window
  instead of a shell pane. To make Cmd+D open a shell split, set
  `programs.nvim_split_delegation = false` in `config.toml`.
- **Tab pages:** Neovim tab pages map to Thurm tabs. This covers `:tabnew`,
  `:tabclose`, `:tabonly`, and `<C-w>T`. When you click a pane or switch Thurm
  tabs, its Neovim window and tab become current.
- **`<C-w>` layout sync:** In tiled windows, `<C-w>` commands act on Thurm's
  panes:
  - Focus: `<C-w>h/j/k/l` (and `<C-w><C-h/j/k/l>`, arrow keys)
  - Move to edge: `<C-w>H/J/K/L`
  - Resize: `<C-w>|` and `<C-w>_` (and `<C-w><C-_>`)
  - Swap and rotate: `<C-w>x` (`<C-w><C-x>`), `<C-w>r` (`<C-w><C-r>`), `<C-w>R`
  - Equalize: `<C-w>=`
  - Move to a new tab: `<C-w>T`
  Inside floating windows, `<C-w>` keeps its native Neovim behavior.
- **Opening files from Thurm inspectors:** In the
  [Diff inspector](/agents/#diff-inspector), [Agent chat](/agents/#agent-chat),
  and terminal path actions, **Open in Neovim Split** and **Open in Neovim Tab**
  send the daemon's `NvimOpen` / `NvimSplit` RPCs. These RPCs open the file at its
  target line in the active `thurm-nvim` session. Context menus and inspectors use
  them, and they are separate from the routes of the external `thurm://` URL scheme.
- **Closing windows:** Closing a pane closes its window. Unsaved changes stay in
  the buffer. `:q` in the last window quits Neovim, and `:qa` closes every pane.
  The pane you started from returns to your shell.
- **Pickers and popups:** Pickers open as floating cards over the pane you were
  in. You type in them as usual. A card follows its picker and closes with it, and
  closing the card closes the picker. This works for pickers built as one box of
  windows, such as Snacks, fzf-lua, and mini.pick. For pickers made of separate
  windows, like Telescope, only the window with the focus moves into the card.
  Some popups never take the focus, such as the completion menu, a command-line
  popup, and notifications. They stay drawn inside the pane.
- **Statusline and messages:** Each pane draws its window's statusline. The
  command line and messages appear at the bottom of the current window's pane,
  or in your plugin's popup if you use one.

`thurm-nvim` ships with the app. **Thurm › Integrations › Install Command-Line
Tool** links it into `~/.local/bin` next to `thurm`. Without that link, run it by
its full path. Inside a Thurm pane, `$THURM_BIN_DIR` holds that directory:

```sh
"$THURM_BIN_DIR/thurm-nvim" src/main.rs
```

On Linux, it is in the release archive next to `thurm` and `thurmd`. Set
`THURM_NVIM` to run a different `nvim` binary.

## Limitations

- Plugins that arrange their own windows, such as sidebars and layout managers,
  don't get the placement they expect.
- Long messages still show the "Press ENTER" prompt.
