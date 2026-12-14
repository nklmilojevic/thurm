# Managed chat

Use managed chat when you want to follow a conversation on another device, answer an agent's question there or hand the next turn to a different agent. The daemon runs the provider on the host. Terminal agents keep their existing transcript and input controls.

## Enable a host

Choose a project you trust, including its subdirectories and agent configuration. Install the provider on the daemon host, sign in there and edit the existing `[agents]` section in `config.toml`. Use the project's absolute physical path from `pwd -P`.

```toml
[agents]
managed_roots = ["/path/to/project"]
managed_remote = false
managed_persist = false
```

**Save your work before a full restart.** Restarting stops running pane processes. See [daemon controls](https://docs.thurm.rs/sessions/#daemon-controls). Restart the daemon and run `thurm chat list`. An empty root list disables the feature. The first managed request checks every root. If a directory is missing, restore it and try again. If you change the configured paths, restart after saving your work. Availability checks local installation. Login, SDK compatibility and model access can still fail at launch.

Set `managed_remote = true` only if you trust the authorized devices with **all managed conversations, project access and provider decisions** on this daemon. This includes previous history. A pane share doesn't grant access. An older daemon or client can still use terminal chat. The managed protocol uses the existing connection and has no separate push channel.

## Moving between Chat and Terminal

Open **Chat** in a pane (Shift-Command-M on Mac). If the pane already runs a supported agent, Chat opens its live transcript unless you have selected a different conversation or started a draft. Type in either view to talk to that same process. The transcript depends on the provider’s hooks and history. Older terminal sessions remain with the original provider. To start a separate daemon thread, choose **New Chat**. Each device remembers your provider choice for new conversations on that host.

For a daemon thread, choose **Open in Terminal**. Thurm opens a dedicated pane on the host and leaves your shell alone. Repeating the action returns to the same live pane. Switch that pane to Chat to read the same thread. A shell pane with one matching unarchived thread can reopen it automatically. If several threads match, select one from the library.

The terminal client follows the daemon’s history, tool events and decisions. Switching views does not run the provider again. Drafts stay in their respective composers until you send them. Opening a terminal view exposes messages in its scrollback and to anyone you share that pane with. Anyone with interactive access to the pane can send messages, stop turns and answer approval requests through the terminal, even without direct managed API access. Use read-only sharing for observers. On a host running an older daemon, use the existing Chat and Terminal views separately.

Use `thurm chat list` to find a thread ID. Run `thurm chat attach THREAD` in an interactive shell to follow it there, or `thurm --json chat terminal THREAD` to create or find its dedicated pane. Enter a message to submit it. Use `/answer TEXT` then `/confirm` for the current question or approval, `/stop` to interrupt the current turn, and `/quit` to detach. Detaching leaves the conversation running.

Mobile access requires a compatible app and remote access enabled on the host. The daemon checks the source pane’s directory when starting a thread.

## Provider setup

Set environment variables on the daemon before launch. Use trusted executables outside the project. Each provider runs under the host account. Project roots limit the initial directory. Provider permissions and sandboxing determine access to files and tools. The terminal permission rules under `[agents.policy]` do not govern managed approvals. Review each request in managed chat.

| Provider | Host requirements and behavior |
| --- | --- |
| Codex | App Server, tested with CLI 0.177.4. Standard access starts read-only. See the Full Access option below. For sandboxed workspace edits and commands set `THURM_MANAGED_CODEX_WRITE=1` and configure a dedicated Codex home as described below. In-sandbox actions can run without individual prompts. Review escalation requests carefully. Supports steering, plan mode, effort, images and questions. |
| Claude | Node 22 or later, Claude CLI 2.1.346 and `@anthropic-ai/claude-agent-sdk@0.3.346`. Requests approval for Read, Edit and Write. |
| OpenCode | Node 22 or later, CLI 1.19.6 and `@opencode-ai/sdk@1.19.6`. Chat only over an authenticated loopback server. Set the provider API key in the daemon environment. This profile does not load interactive logins, project configuration or plugins. Tools and language servers are disabled. Avoid checkout paths with percent escapes. Model IDs use `provider/model`. Displays the final response. |
| Pi | RPC, tested with 1.10.0. Chat and steering with tools and extensions disabled. |
| Antigravity | Install and sign in to `agy` on the host. Enable `managed_persist` because Antigravity stores native sessions. Thurm discovers `agy` automatically and runs `agy acp` with sandboxing enabled and default customizations disabled. Antigravity controls which tools require approval. Select an effort-specific model from `agy models` or use the default. Supports resume and handoff. Tested with 1.5.30. |
| ACP | Set `THURM_ACP_COMMAND` to a JSON array such as `["/opt/bin/agent","acp"]`. Use an agent configured to request permission before tools and disable automatic project hooks. The agent enforces its own policy. Resume requires session/resume or loadSession support. With persistence off, set `THURM_MANAGED_ACP_EPHEMERAL=1` only when you have verified the agent keeps no local transcripts. |

For sandboxed Codex writing, point `THURM_MANAGED_CODEX_HOME` to a private, separately authenticated absolute Codex home outside all workspaces. Keep it separate from interactive configuration. Reusable allow rules could bypass individual decisions, so keep the rules directories empty in that home and in system and managed profiles. Keep policy unchanged during turns.

### Codex Full Access

Run `thurm set agents.managed_codex_full_access true` locally on a host you control. This allows **all authorized managed clients**, including remote clients when `managed_remote` is enabled, to run Codex with your host account’s filesystem and network access without approval prompts. Trusted roots still control the starting directory. They do not limit where commands can read or write.

New Codex chats on supported Mac and iOS clients default to **Full Access · Never ask** on an opted-in host. Choose standard access in the composer to use the host’s read-only or workspace-write policy. Each device remembers the choice for that host. The CLI requires an explicit `thurm chat start --provider codex --full-access '…'`. Existing sessions retain their original permissions. New handoff sessions use standard permissions.

Run `thurm set agents.managed_codex_full_access false` locally to stop active Full Access turns and prevent further launches under that policy. Work already performed by commands remains on the host.

When the daemon starts with only system directories on its search path, it also checks common installation locations including Homebrew, Nix profiles and `~/.local/bin`. It does not run shell startup files to discover providers.

For Claude and OpenCode, install the matching SDK under `managed/node_modules` in the Thurm config directory, outside your project roots. For example, with the default config location, run `npm install --prefix "$HOME/.config/thurm/managed" --ignore-scripts --save-exact @anthropic-ai/claude-agent-sdk@0.3.346`. To use a different installation, set `THURM_MANAGED_NODE_MODULES` to its absolute node_modules directory in the daemon environment.

Model names, skill references and slash commands depend on provider support. A reference in a prompt does not upload a file. Only attach images to a provider offering that control.

## Work across devices

The host advertises each of these features separately. Older hosts can still provide the original managed controls.

- **Composer.** Codex and Pi can list available models. Codex can list skills for the current project. If discovery fails, enter the model ID manually. The host reports its tool policy. Model changes cannot expand that policy. Choose up to four images for a supported turn and remove any you decide to keep private. The entire request must fit in 4 MiB after encoding.
- **Queue.** While a resumable turn runs, queue up to eight plain-text follow-ups. Review, edit, pause or remove them from another device. The host advances after success. Failure, interruption or restart pauses remaining work. With persistence enabled, a restart during dispatch can leave a delivery warning containing the original prompt. Check the provider before retrying. Thurm never replays an uncertain prompt automatically. Refresh before editing if another device has changed the queue. A draft on one device stays there until you submit or queue it.
- **Library.** Pin a conversation to find it quickly. Archive to hide it from the active list and restore it later. Archives still count toward the host limit. A finished child task can be marked read independently of reviewing its result.
- **Activity.** Expand grouped work to inspect commands and changes. Providers may also report plan steps or token counts. Token totals alone do not tell you how much context remains.

## Transfer a turn or delegate work

Choose **Continue** to switch sessions in the current thread, **Review** for a separate review, **Fork** to branch at a selected event or **Delegate** to send only the task instructions. Read the outgoing text and omissions before committing. Filters can miss credentials in prose. Historical messages may contain misleading instructions. A transfer starts a fresh session and excludes raw tool state and attachments.

For a review, select messages and tracked files, then check the exact outgoing text. Selecting a file includes its text patch against the current commit, including staged and unstaged changes. Binary files, untracked content and submodule contents are excluded from patch selection. Large changes may be unavailable. If a selected change becomes stale, refresh the diff and prepare another preview. Including a patch in the prompt does not install it in the target checkout.

A shared checkout exposes local changes and untracked files. Avoid simultaneous edits. New worktree and `--isolation worktree` require a local client. Remote clients can only choose Shared. Thurm creates each task checkout under the most specific trusted root. Thurm excludes verified, registered task worktrees from shared checkout verification. Other nested repositories can prevent verification. Use a dedicated trusted parent containing only the intended projects if you want sibling worktrees. A detached worktree starts at the source checkout’s current `HEAD` shown in the preview and excludes uncommitted files. Forking at an earlier event changes only the transferred history. It does not rewind files. Keep the checkout path from the preview. Review changes there before integrating them. Cancellation and thread deletion preserve populated worktrees.

```sh
thurm chat start --pane 42 --provider codex 'Review the parser'
thurm chat page THREAD
thurm chat preview THREAD --seq 12 --mode delegate --provider codex --isolation worktree 'Check boundary cases'
thurm chat commit PREVIEW_ID
thurm chat tasks THREAD
thurm chat result TASK_ID
```

Substitute the actual pane, thread, latest sequence and returned IDs. Use `-` to read sensitive instructions or answers from stdin. For scoped delegation use `thurm mcp --pane 42 --delegate-from THREAD --delegate-provider pi`. Only Pi with tools disabled currently offers `scoped_delegate`. Other providers may expose tools beyond the task's checkout. Use an explicit managed preview for those. Each MCP session can access only the tasks it created. Supply a unique `request_id` and approved `text` to `task_delegate`. Reuse both unchanged in the same session to recover a lost reply. Supply the original `turn_id` as well as `task_id` to cancel. See `thurm skill show` for retries and cancellation.

## Recovery and rollback

Closing a view stops polling. Use Stop to interrupt work. The first accepted decision wins. After a connection loss, inspect the transcript before retrying. If the daemon still holds the receipt, choose **Check receipt** on Mac or repeat the identical CLI command and input with the `--retry UUID@MILLIS` token printed on transport failure. Retry only looks up a saved result. It never starts a new turn. The window is 15 minutes from the original request. Restarting without persistence loses receipts. Check the provider and checkout for prior effects before sending anything again after a restart. Thurm does not automatically resend interrupted turns.

By default daemon history is in memory. In this mode Codex, Claude, Pi and OpenCode cannot resume a native session. Use Continue to review and send context to a fresh session. ACP retention and resume depend on the configured agent.

Set `managed_persist = true` to enable the encrypted Thurm journal **and provider-native histories that may be plaintext**. For Codex and Pi you must also set `THURM_MANAGED_PROVIDER_HISTORY=1` to permit native session storage and resume. OpenCode uses separate data under `$XDG_DATA_HOME/thurm/managed/opencode` (by default `~/.local/share/thurm/managed/opencode`). Protect provider data and backups separately. Provider-side retention, logs and caches are independent of this switch. The Thurm journal expires on load after 30 days without a save. Missing keys or invalid ciphertext block access. The set of trusted roots is bound to the journal. Before changing it, stop the daemon and archive the managed-chat directory in its state directory or restore the original settings. Restoring this encrypted archive requires the original keyring key, daemon state path and same set of project roots. Provider-native histories have separate retention. Deleting a thread does not delete those histories.

The daemon retains up to 24 threads with up to 1,024 events or 128 KiB per thread. It permits eight active turns and stops turns after an hour. Delete linked children first when making room. To pause new turns without restarting, create an empty directory named `managed-chat.paused` inside the daemon’s [state directory](https://docs.thurm.rs/sessions/#saved-state). Previously admitted turns can still run. History, receipt checks and Stop remain available. Remove the empty directory to resume admission.

To start paused after a restart, save your work and restart the daemon with `THURM_MANAGED_PAUSED=1`. Only persisted history survives that restart. Clear the root list and restart to disable managed chat entirely. An in-place upgrade can defer while turns are active or in-memory history would be lost.

For an offline integration check, build the debug binaries with `cargo build --locked -p thurm-cli -p thurm-daemon` and run `python3 scripts/test-managed-chat.py`. The script uses a disposable daemon and scripted ACP peer.
