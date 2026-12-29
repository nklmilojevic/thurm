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

The hooks for Claude Code, Codex, Pi, Antigravity (`agy`), and OpenCode give
Thurm turn completion events, permission prompts, and session IDs. Check and
install them with:

```sh
thurm hooks status
thurm hooks install --agent claude
thurm hooks install --agent codex
thurm hooks install --agent pi
thurm hooks install --agent agy
thurm hooks install --agent opencode
```

These commands update each agent's configuration files:

- Claude Code: `~/.claude/settings.json`
- Codex: `~/.codex/hooks.json`
- Pi: `~/.pi/agent/extensions/thurm.js`
- Antigravity: `"thurm"` hook entries in `~/.gemini/config/hooks.json`
- OpenCode: `~/.config/opencode/plugins/thurm.js`

Without `--agent`, Thurm selects supported agents whose configuration
directories exist. Use `thurm hooks uninstall --agent claude`, `--agent codex`,
`--agent pi`, `--agent agy`, or `--agent opencode` to remove Thurm hooks. Run
agents inside Thurm so their processes inherit `THURM_PANE_ID`.

You rarely need to run these commands yourself. When Thurm launches `claude`,
`codex`, `pi`, `agy`, or `opencode` and its hooks are missing, the daemon adds
them first. It keeps a backup of JSON settings files (`settings.json.thurm-backup`
or `hooks.json.thurm-backup`). This includes agents installed after Thurm, on this
Mac or on a remote host. Set `agents.install_hooks = false` to turn this off.

Automatic setup fills missing events and leaves existing Claude Code and Codex
commands and filters in place. Older commands can still show as installed even
if the agent runs them through fish and they fail. To update the shell syntax,
run the install command for the affected agent and restart its session.

```sh
thurm hooks install --agent claude
thurm hooks install --agent codex
thurm hooks install --agent agy
```

Reinstalling restores coverage for every event, including commands previously
limited by a matcher. Codex may ask you to review the updated commands again.
If you start Codex manually and its shared server misses pane events, use
`codex --no-daemon` on versions that list the option in `codex --help`.

When a session starts, the hook also tells the agent which pane it runs in, and
that the `thurm` CLI can control Thurm.

Hooks support `thurm wait --agent-done --timeout 120`, session titles, and
notifications when turns finish. Without hooks, Thurm detects agents from process
and screen information. That information cannot give the same completion signal.

## Attention inbox

**Shell › Agent Attention Inbox…** (⌘⇧I) opens an inbox that lists the live agent
panes on this Mac and on connected remote hosts. It orders them by urgency:
**Permission** first, then **Needs Input**, **Failed**, and **Working**.

For a pending permission prompt, Thurm shows an inline permission dock in the app
and in the [Web Cockpit](/remote/#in-a-browser). The dock has four choices:
**Allow Once**, **Allow for Session**, **Deny**, and **Deny with Reason**. To
answer from a terminal or script:

```sh
thurm agent pending --pane 12
thurm agent answer --pane 12 --allow-once
thurm agent answer --pane 12 --allow-for-session
thurm agent answer --pane 12 --deny-with-reason "use rg instead of grep"
thurm agent interrupt --pane 12
```

`thurm agent pending` prints the verbatim tool or command request that the agent
hook reported, when the hook reported one. If a prompt has no verbatim request,
`thurm agent answer` refuses `--allow-once` and `--allow-for-session`, so you do
not approve a request you have not seen. To answer anyway, pass
`--allow-unverified` or an explicit `--prompt ID`. `thurm agent interrupt` sends
the agent's interrupt sequence to stop a working turn. Lua plugins can do the same
with `thurm.agent.pending`, `thurm.agent.answer`, and `thurm.agent.interrupt`. See
[Plugins and scripting](/plugins/#the-lua-api).

Thurm sends agent notifications only for panes without focus. If they do not
appear, check the macOS notification permissions and `[notifications]`. With hooks
installed, permission notifications have **Approve** and **Deny** buttons. Thurm
withdraws the notification once you answer in the terminal, press a key in the
pane, or the agent moves on.

## Permission policies

To allow, deny, or escalate permission prompts automatically, with the same rules
for every agent, configure `[agents.policy]` and `[[agents.policy.rules]]` in
`config.toml` or in **Settings**. Thurm checks the rules in order, and the first
match applies:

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

Each rule must set at least one selector: `agents`, `tools`, `command_glob`,
`command_regex`, `path_glob`, `workspace`, or `repo`. A rule may also set
`within_repo` and the explicit safety opt-ins `allow_outside_repo`,
`allow_shell_operators`, and `allow_destructive`. `within_repo = true` cannot be
combined with `allow_outside_repo = true`. When `audit_enabled = true`, the daemon
records every decision in its audit log:

```sh
thurm agent audit
thurm agent audit --pane 12 --action escalate -n 25
thurm agent audit --clear
```

## Agent chat

**View › Show Agent Chat** (⌘⇧M) shows or hides a native view of the structured
transcript, for panes that run a supported coding agent. To open agent panes in
chat view by default, set `[agents] default_view = "chat"`. The default is
`"terminal"`.

Agent chat shows the structured turn history as it arrives. Its composer has
autocomplete, and images show as inline previews. You can open referenced files
with Quick Look, in a Neovim split or tab, or in Leaf. The
[Web Cockpit](/remote/#in-a-browser) also shows the transcript.

On Mac, open **Changes** to review edits in the loaded transcript, **Plan** to
check progress, or **Activity** to inspect tool calls. In a narrow split, the
inspector covers the conversation. Press Escape to close it. Select prose to
copy it, use ⌘F to search, or choose **Jump to latest** (⌘↓) to follow new
messages again.

Return and ⌘Return send a message. Shift-Return adds a line. While the agent is
working, **Queue next** waits for the next turn. Edit or reorder local follow-ups
in the queue above the composer. An ACP agent manages its own queue and reports
the count. When available, **Other delivery options** lets you explicitly steer
the current turn or interrupt and send. If delivery is unconfirmed, check the
transcript before resending. Each pane reserves space for up to eight recovery
entries and 64 MiB of prompt text and in-memory image data. If a send would
exceed either limit, the draft stays in the composer. Review saved prompts or
remove attachments to make room.

To restore the classic Mac layout, quit Thurm, run
`defaults write com.thurm.terminal agentChatWorkspaceEnabled -bool false`, and
reopen Thurm. Use `-bool true` to return to the default workspace. Both layouts
use the same delivery controls.

On Mac, choose **Hand Off** in the composer. Narrow splits show only the
branching-arrow icon. On iPad and iPhone, choose **Hand Off** in the composer
or the chat header menu. Choose **Continue…** to have another agent pick up
the work or **Review…** to ask for a review.
Choose a target preset in the sheet and confirm the handoff.

### Upgrading from managed chat

The parallel managed chat stack (`thurm chat` and daemon-hosted managed threads)
has been removed in favor of terminal-native agent chat. Terminal panes do not
import managed threads, and this build does not open old managed journals.

Before shutting down an older daemon or replacing the binaries:

1. Finish or stop any active managed turns.
2. Save any transcript content you want to keep privately using the old CLI:
   run `thurm chat list` to list threads, then page each thread with
   `thurm --json chat page THREAD --after SEQ` until `more` is `false`.
3. Memory-only managed threads vanish on a full daemon restart and can only be
   saved while the old daemon is still running.
4. Persisted journals (`managed-chat/state.seal` in the daemon state directory)
   are left untouched on disk and are not deleted on startup. To inspect a
   sealed journal later, keep a compatible older build alongside the encrypted
   state file, the original keyring key, the state path, and your trusted-root
   config (subject to the older journal's expiry window).

## Diff inspector

**View › Show Diff Inspector** (⌘⌥G) opens a drawer with the Git diff of the
focused pane's repository. It has four scopes: **Working** (staged, unstaged, and
untracked changes), **Staged**, **Unstaged**, and **Commit**, which has a picker
for recent commits. You can add review comments on a line or hunk, and Thurm sends
them to the pane's agent. You can also open changed files with
**Open in Neovim Split**, **Open in Neovim Tab**, **Open in Leaf**,
**Quick Look**, or **Copy Path**.

The CLI and the Lua functions `thurm.git.diff` and `thurm.git.commits` show the
same scopes:

```sh
thurm diff
thurm diff --staged --stat
thurm diff --commit HEAD~1
thurm commits -n 10
```

## Todo checklist

**View › Show Todo Inspector** (⌘⌥B) opens a drawer with a checklist. The
checklist belongs to a pane or to a shared named list, and it updates live. It is
also in the Web Cockpit's **Tasks** tab and on iOS. Agents and scripts can update
checklists without writing to the terminal scrollback:

```sh
thurm todo group "Verification"
thurm todo add "Run workspace tests"
thurm todo start 1
thurm todo next
thurm todo --list release-prep get
```

## Task arena

To run agent experiments in separate worktrees in parallel, and compare the
candidates side by side, use **Shell › New Agent Task…** (⌘⇧K),
**Shell › Compare Agents in Arena…**, or `thurm task`:

```sh
thurm task new --preset claude --prompt "Add retry backoff" --wait
thurm task compare --presets claude,codex --prompt "Fix parser edge case"
thurm task list
thurm task diff TASK_ID
thurm task merge TASK_ID --strategy squash --cleanup
thurm task cleanup TASK_ID
```

A local task picks its backend automatically: APFS copy-on-write (`cow`),
`git-worktree`, or `jj-workspace`. Pass `--backend` to choose one. To pass an
active pane's transcript, todo checklist, and scoped diff to another local agent
preset, in `continue` or `review` mode, run:

```sh
thurm task handoff --to codex --mode review --scope working
```

To hand a local repository to a remote host, use `thurm handoff --remote
NAME`. See [Remote workspaces](/remote/#hand-off-a-repository).

A repository can have a `.thurm.toml` file at its root. The file defines setup
commands and symlinked build caches for new task worktrees:

```toml
[task]
backend = "auto" # "auto", "cow", "git-worktree", or "jj-workspace"
base = "main"
cache_symlinks = ["target", "node_modules"]
setup = ["npm ci"]
teardown = ["pkill -f dev-server || true"]
```

Thurm rejects secret and VCS paths in `cache_symlinks`, such as `.env`, `.git`,
or `.ssh`. It never runs `setup` or `teardown` commands without explicit
repository trust, pinned to a SHA-256 hash (`--trust`, `--no-setup`, or
confirmation in the macOS prompt).

## MCP server

`thurm mcp` runs a built-in Model Context Protocol server that fails closed. It
uses stdio by default. With `--http [ADDR]`, it uses Streamable-HTTP on loopback
only, restricted to `127.0.0.0/8` or `::1`. `--token-file PATH` writes the bearer
token to a file with mode `0600`, using `O_NOFOLLOW`:

```sh
thurm mcp                              # scoped to $THURM_PANE_ID (+ child panes)
thurm mcp --workspace my-project       # scoped to one local workspace
thurm mcp --todo-list sprint           # also allow a shared named todo list
thurm mcp --http 127.0.0.1:0 --token-file ~/.local/state/thurm/mcp.token
thurm --remote devbox mcp --workspace app
```

Without `--workspace`, `--pane`, or `--allow-all-workspaces`, `thurm
mcp` limits itself to `$THURM_PANE_ID` and the child panes created with
`pane_split`. With `--remote`, you must pass a scope flag. To allow access across
workspaces, pass `--allow-all-workspaces`.

`thurm mcp` provides 16 typed tools:

| Category | Tools |
| --- | --- |
| Panes | `panes_list`, `pane_info`, `pane_split`, `pane_close`, `pane_send`, `pane_wait`, `pane_capture` |
| Todos | `todo_lists`, `todo_get`, `todo_set`, `todo_mutate`, `todo_clear` |
| Git & ports | `diff_get`, `diff_commits`, `ports_list` |
| Browser | `browser_open` |

`pane_capture` blanks concealed text (`SGR 8`). `browser_open` accepts only
`http://` and `https://` URLs.

## Resume and fork

With hooks and a known session ID, run `thurm fork --split right` from a Claude
Code, Codex, Pi, or OpenCode pane to fork the agent session into a separate
branch. The fork uses the agent's own command: `claude --resume <id> --fork-session`,
`codex fork <id>`, `pi --fork <id>`, or `opencode --session <id> --fork`. Use
`--pane ID` to select another source pane. Without `--split`, the fork opens in a
new tab. The installed agent must support its configured fork command.

After a daemon restart, saved sessions can use agent resume commands.
See [Sessions](/sessions/) for the limits of restoration.

## Custom presets and detection

To replace the default preset list:

```toml
[agents]
presets = [{ name = "My Bot", command = ["mybot"] }]
```

With an empty preset list, Thurm uses the installed built-in agents. To define
another agent, add an `[[agents.define]]` block. `processes` matches executable
names. `argv` matches parts of process arguments. `working` and `attention` match
screen text. `working_title` lists spinner frames that the window title shows as a
separate word. Once the agent shows one of them, Thurm uses the title, not output
activity, to decide between working and idle.
Optional launch, resume, and fork commands control how Thurm starts that agent.
See the [configuration reference](/configuration-reference/) for a full example.

## Agent skill

The thurm skill tells agents how to control Thurm. With it, an agent can open
panes, run commands in them, read their output, and wait for commands and other
agents. Install it with:

```sh
thurm skill setup
```

Setup installs it to `~/.claude/skills/thurm` for Claude Code,
`~/.agents/skills/thurm` for Codex, OpenCode and Pi, and
`~/.gemini/config/skills/thurm` for Antigravity. The skill only tells the agent to
run `thurm skill show`. That command prints the guide for the installed version,
so upgrading Thurm updates the guide. `thurm skill status` shows where the skill
is installed, and `thurm skill remove` removes it. **Thurm › Integrations** does
the same. On remote hosts, `thurm remote doctor --fix` offers to install it.
