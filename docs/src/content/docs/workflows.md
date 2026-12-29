---
title: Layout templates and events
---

## Reuse a tab layout

Export the tab that contains the current pane:

```sh
thurm layout export --output project.json
```

Outside a Thurm pane, add `--pane ID`. The template contains the split directions,
split sizes, tab title, and working directories. It does not contain pane IDs,
remote host names, terminal output, or live process arguments. Templates cannot
hold tiled browser previews or tiled plugin blocks, so `thurm layout export`
fails if the tab contains either. Floating terminal panes and floating plugin
blocks are omitted with a warning. Each exported pane starts a shell when you
apply the template.

You can add a `command` argument array to a pane. For example:

```json
{
  "version": 1,
  "title": "Project",
  "root": {
    "type": "split",
    "dir": "right",
    "ratio": 0.6,
    "first": { "type": "pane", "cwd": "/path/to/project" },
    "second": {
      "type": "pane",
      "cwd": "/path/to/project",
      "command": ["cargo", "test"],
      "hold": true
    }
  }
}
```

Apply it with:

```sh
thurm layout apply project.json
```

Keep the desktop app open. This command creates a new workspace with one tab.
It runs commands from the template and prints the new pane IDs as JSON. Check
the commands before you apply a template from another source. Commands use
literal arguments. Shell operators and variable expansion need an explicit
shell command, such as `["sh", "-c", "your command"]`.

The CLI checks the full template before it creates panes. It waits up to 10 seconds
for a desktop app to confirm that it installed the tab. The app must commit the
request before it changes the layout. A timeout before this commit cancels the
request and closes the new panes. If pane creation fails, or the app rejects the
request before commit, the CLI also closes the new panes.

After commit, the app owns the panes. If its confirmation is late or the connection
is lost, the CLI reports an error and lists the pane IDs that it kept. The CLI keeps
them so that it does not close panes the app may already use. A command that already
started can have effects that closing its pane does not undo.

Templates can have up to 64 panes and 16 split levels. Split ratios must be from
0.05 to 0.95. `hold` keeps a pane open after its command ends.

Use `--remote NAME` to export or apply a layout on a connected remote host.
Directories and commands then refer to that host. The app must keep its remote
connection open. Plain `thurm layout` still prints the saved session layout.

## Read state changes

```sh
thurm events --json
thurm events --json --pane 42
thurm events --filter PaneClosed,LayoutChanged
thurm --remote devbox events --json
```

Each line is one JSON event. The stream contains `PaneInfo`, `PaneExited`,
`PaneClosed`, `ConfigReloaded`, and `LayoutChanged` events. Thurm sends a `PaneInfo`
event when a pane's state changes. That state is the title, the working directory,
progress reports, and the agent state when an agent is present. With shell
integration, it also includes the shell returning to a prompt. `--pane` limits the
stream to events for that pane. `--filter` takes a comma-separated list of those
event types and drops the others. It also accepts `pane_closed` and other snake_case
spellings. You can combine both options. The stream does not contain terminal
output or notifications. Output is always JSON Lines, with or without `--json`.

Example:

```json
{"PaneClosed":{"pane":42}}
```

If panes change faster than you read the events, Thurm replaces a pane's unread
`PaneInfo` event with its newest one. The stream can skip intermediate states, but
it always ends on the current state.

A daemon older than the CLI leaves out the `PaneInfo` changes that come from a
pane's output, such as prompts, directories, titles, and progress.

Events report only the changes after the connection starts. They are not a saved
history or a complete initial snapshot. To read current state, use `thurm --json list`
and `thurm layout`. When an event arrives, read current state again if you need it.

The command fails if the connection closes or its event buffer fills. Reconnect
and read current state again. The command does not reconnect or replay events on
its own. Press Ctrl+C to stop it.

## Parallel agent worktrees

To run an agent in its own worktree, compare parallel candidates, or hand work from
one agent to another, use `thurm task` or the menu items **Shell › New Agent Task…**
and **Shell › Compare Agents in Arena…**. You can add repository setup in
`.thurm.toml`. See [Task arena](/agents/#task-arena).
