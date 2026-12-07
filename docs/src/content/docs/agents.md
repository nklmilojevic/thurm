---
title: Coding agents
---

Thurm detects supported agent processes and shows their status. Launch presets
start tools that are already installed. Thurm does not install those tools or
configure their accounts.

```sh
thurm presets
thurm launch Codex
thurm agents
```

Use the preset name shown by `thurm presets`. Add `--split right` to launch in
a split or `--cwd PATH` to select a working directory. Cmd+Shift+A opens the
agent switcher.

Use [Agent prompts](/agent-prompts/) to submit text and wait for the same turn.
Use [Agent reporting and diagnostics](/agent-integration/) to inspect detection
or add support for another agent.

## Install hooks

Claude Code, Codex, Pi, Antigravity (`agy`), and OpenCode hooks provide turn
completion events, permission prompts, and session IDs. Check and install them
with:

```sh
thurm hooks status
thurm hooks install --agent claude
thurm hooks install --agent codex
thurm hooks install --agent pi
thurm hooks install --agent agy
thurm hooks install --agent opencode
```

These commands update each agent's configuration files:

- **Claude Code:** `~/.claude/settings.json`
- **Codex:** `~/.codex/hooks.json`
- **Pi:** `~/.pi/agent/extensions/thurm.js`
- **Antigravity:** `"thurm"` hook entries in `~/.gemini/config/hooks.json`
- **OpenCode:** `~/.config/opencode/plugins/thurm.js`

Without `--agent`, Thurm selects supported agents whose configuration
directories exist. Use `thurm hooks uninstall --agent claude`, `--agent codex`,
`--agent pi`, `--agent agy`, or `--agent opencode` to remove Thurm hooks. Run
agents inside Thurm so their processes inherit `THURM_PANE_ID`.

You rarely need to run these yourself. When Thurm launches `claude`, `codex`,
`pi`, `agy`, or `opencode` and its hooks are missing, the daemon adds them
first, keeping a backup of JSON settings files (`settings.json.thurm-backup` or
`hooks.json.thurm-backup`). This includes agents installed after Thurm, on this
Mac or on a remote host. Set `agents.install_hooks = false` to turn it off.

When a session starts, the hook also tells the agent which pane it runs in and
that the `thurm` CLI can drive Thurm.

Hooks support `thurm wait --agent-done --timeout 120`, session titles, and
notifications when turns finish. Without hooks, detection uses process and
screen information, which cannot provide the same completion signal.

## Attention inbox

**Shell › Agent Attention Inbox…** (⌘⇧I) opens a cross-host inbox aggregating
live agent panes across this Mac and connected remote hosts, ordered by urgency:
**Permission** > **Needs Input** > **Failed** > **Working**.

For pending permission prompts, Thurm surfaces an inline permission dock in the
app (and in the [Web Cockpit](/remote/#in-a-browser)) with four choices:
**Allow Once**, **Allow for Session**, **Deny**, and **Deny with Reason**. From
a terminal or script:

```sh
thurm agent pending --pane 12
thurm agent answer --pane 12 --allow-once
thurm agent answer --pane 12 --allow-for-session
thurm agent answer --pane 12 --deny-with-reason "use rg instead of grep"
thurm agent interrupt --pane 12
```

`thurm agent pending` prints the verbatim tool or command request reported by
the agent hook when available. To prevent blind approvals, `thurm agent answer`
refuses `--allow-once` and `--allow-for-session` when a prompt has no verbatim
request unless you pass `--allow-unverified` (or an explicit `--prompt ID`).
`thurm agent interrupt` sends the agent's interrupt sequence to stop a working
turn. Lua plugins can drive the same workflow through
`thurm.agent.pending`, `thurm.agent.answer`, and `thurm.agent.interrupt` (see
[Plugins and scripting](/plugins/#the-lua-api)).

Agent notifications apply to unfocused panes. Check macOS notification
permissions and `[notifications]` if they do not appear. With hooks installed,
permission notifications carry **Approve** and **Deny** buttons; once you answer
in the terminal, press a key in the pane, or the agent moves on, the
notification is withdrawn.

## Permission policies

To auto-allow, deny, or escalate permission prompts consistently across agents,
configure `[agents.policy]` and ordered first-match `[[agents.policy.rules]]`
in `config.toml` (or in **Settings**):

```toml
[agents.policy]
default = "ask"          # "ask" (default), "escalate", or "deny"
audit_enabled = true
audit_max_entries = 1000 # 10..=10000

[[agents.policy.rules]]
name = "allow-cargo-test"
action = "allow"         # "allow", "deny", "escalate", or "ask"
agents = ["claude", "codex"]
tools = ["Bash"]
command_glob = "cargo test*"
within_repo = true
```

Each rule must specify at least one selector (`agents`, `tools`, `command_glob`,
`command_regex`, `path_glob`, `workspace`, or `repo`), and may include
`within_repo` plus explicit safety opt-ins (`allow_outside_repo`,
`allow_shell_operators`, `allow_destructive`). `within_repo = true` cannot be
combined with `allow_outside_repo = true`. Every decision is recorded in the
daemon's audit log when `audit_enabled = true`:

```sh
thurm agent audit
thurm agent audit --pane 12 --action escalate -n 25
thurm agent audit --clear
```

## Agent chat

**View › Show Agent Chat** (⌘⇧M) toggles a native structured transcript view
for panes running a supported coding agent. To open agent panes in chat view by
default, set `[agents] default_view = "chat"` (`"terminal"` is the default).

Agent chat streams structured turn history, supports composer autocomplete and
inline image previews, and lets you open referenced files with Quick Look,
Neovim split/tab, or Leaf. The same structured chat view is available in the
[Web Cockpit](/remote/#in-a-browser).

## Diff inspector

**View › Show Diff Inspector** (⌘⌥G) opens a scoped Git diff drawer for the
focused pane's repository across four scopes: **Working** (staged + unstaged +
untracked), **Staged**, **Unstaged**, and **Commit** (with a recent commit
picker). You can attach inline line or hunk review comments straight back to the
pane's agent, or open changed files via **Open in Neovim Split**, **Open in
Neovim Tab**, **Open in Leaf**, **Quick Look**, or **Copy Path**.

Inspect the same scopes from the CLI or Lua (`thurm.git.diff`,
`thurm.git.commits`):

```sh
thurm diff
thurm diff --staged --stat
thurm diff --commit HEAD~1
thurm commits -n 10
```

## Todo checklist

**View › Show Todo Inspector** (⌘⌥B) opens a live checklist drawer bound to a
pane or a shared named list (also accessible in the Web Cockpit's **Tasks** tab
and on iOS). Agents and scripts can update checklists without polluting terminal
scrollback:

```sh
thurm todo group "Verification"
thurm todo add "Run workspace tests"
thurm todo start 1
thurm todo next
thurm todo --list release-prep get
```

## Task arena

Isolate agent experiments in parallel worktrees and compare candidates side by
side using **Shell › New Agent Task…** (⌘⇧K), **Shell › Compare Agents in
Arena…**, or `thurm task`:

```sh
thurm task new --preset claude --prompt "Add retry backoff" --wait
thurm task compare --presets claude,codex --prompt "Fix parser edge case"
thurm task list
thurm task diff TASK_ID
thurm task merge TASK_ID --strategy squash --cleanup
thurm task cleanup TASK_ID
```

Local tasks choose automatically between APFS copy-on-write (`cow`),
`git-worktree`, and `jj-workspace` (`--backend`). To pass an active pane's
transcript, todo checklist, and scoped diff to another agent preset locally (in
`continue` or `review` mode), run:

```sh
thurm task handoff --to codex --mode review --scope working
```

For handing a local repository to a remote host, use `thurm handoff --remote
NAME` (see [Remote workspaces](/remote/#hand-off-a-repository)).

Repositories can include a `.thurm.toml` file at the repository root to define
bootstrap commands and symlinked build caches for new task worktrees:

```toml
[task]
backend = "auto" # "auto", "cow", "git-worktree", or "jj-workspace"
base = "main"
cache_symlinks = ["target", "node_modules"]
setup = ["npm ci"]
teardown = ["pkill -f dev-server || true"]
```

Thurm rejects secret and VCS paths (such as `.env`, `.git`, or `.ssh`) in
`cache_symlinks`, and never runs `setup` or `teardown` commands without explicit
SHA-256-pinned repository trust (`--trust`, `--no-setup`, or confirmation in the
macOS prompt).

## MCP server

`thurm mcp` runs a built-in, fail-closed Model Context Protocol server over
stdio (default) or loopback-only Streamable-HTTP (`--http [ADDR]`, restricted to
`127.0.0.0/8` or `::1`, with `--token-file PATH` writing the bearer token mode
`0600` using `O_NOFOLLOW`):

```sh
thurm mcp                              # scoped to $THURM_PANE_ID (+ child panes)
thurm mcp --workspace my-project       # scoped to one local workspace
thurm mcp --todo-list sprint           # also allow a shared named todo list
thurm mcp --http 127.0.0.1:0 --token-file ~/.local/state/thurm/mcp.token
thurm --remote devbox mcp --workspace app
```

When run without `--workspace`, `--pane`, or `--allow-all-workspaces`, `thurm
mcp` pins itself to `$THURM_PANE_ID` (and child panes created via `pane_split`);
with `--remote`, an explicit scope flag is required. Cross-workspace access
requires opting in explicitly with `--allow-all-workspaces`.

`thurm mcp` exposes 16 typed tools:

| Category | Tools |
| --- | --- |
| Panes | `panes_list`, `pane_info`, `pane_split`, `pane_close`, `pane_send`, `pane_wait`, `pane_capture` |
| Todos | `todo_lists`, `todo_get`, `todo_set`, `todo_mutate`, `todo_clear` |
| Git & ports | `diff_get`, `diff_commits`, `ports_list` |
| Browser | `browser_open` |

`pane_capture` blanks concealed text (`SGR 8`) and `browser_open` accepts `http://`
and `https://` URLs only.

## Resume and fork

With hooks and a known session ID, use `thurm fork --split right` from a Claude
Code, Codex, Pi, or OpenCode pane to create a separate branch of the agent
session (`claude --resume <id> --fork-session`, `codex fork <id>`,
`pi --fork <id>`, or `opencode --session <id> --fork`). Use `--pane ID` to
select another source pane. Without `--split`, the fork opens in a new tab. The
installed agent must support its configured fork command.

Saved sessions can use agent resume commands after a daemon restart.
See [Sessions](/sessions/) for the limits of restoration.

## Custom presets and detection

To replace the default preset list:

```toml
[agents]
presets = [{ name = "My Bot", command = ["mybot"] }]
```

An empty preset list uses installed built-in agents. To define another agent,
add an `[[agents.define]]` block. `processes` matches executable names; `argv`
matches parts of process arguments. `working` and `attention` match screen text.
`working_title` lists spinner frames the window title shows as a separate word;
once the agent shows one, the title decides between working and idle instead of
output activity.
Optional launch, resume, and fork commands control how Thurm starts that agent.
See the [configuration reference](/configuration-reference/) for a full example.

## Agent skill

The thurm skill teaches agents to drive Thurm: open panes, run commands in them,
read their output, and wait for commands and other agents. Install it with:

```sh
thurm skill setup
```

It goes to `~/.claude/skills/thurm` for Claude Code, `~/.agents/skills/thurm`
for Codex, OpenCode and Pi, and `~/.gemini/config/skills/thurm` for
Antigravity. The skill only tells the
agent to run `thurm skill show`, which prints the guide for the installed
version, so upgrading Thurm updates it. `thurm skill status` shows where it is
installed, `thurm skill remove` removes it, and **Thurm › Integrations** does
the same. On remote hosts, `thurm remote doctor --fix` offers to install it.
