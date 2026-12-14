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

Restart the daemon and run `thurm chat list`. An empty root list disables the feature. A missing project or a symlink in the configured path prevents startup of the chat service. Availability checks local installation. Login, SDK compatibility and model access can still fail at launch.

Set `managed_remote = true` only if you trust the authorized devices with **all managed conversations, project access and provider decisions** on this daemon. This includes previous history. A pane share doesn't grant access. An older daemon or client can still use terminal chat. The managed protocol uses the existing connection and has no separate push channel.

On Mac, use the pane's chat button or Shift-Command-M. On an enabled mobile client choose Managed Chat from the pane menu. Pick a provider and optionally enter a model ID. A blank model uses the provider default. The daemon checks the source pane's directory when starting a thread. A follow-up uses the thread's directory even if the shell has moved.

## Provider setup

Set environment variables on the daemon before launch. Use trusted executables outside the project. Each provider runs under the host account. Project roots limit the initial directory. Provider permissions and sandboxing determine access to files and tools.

| Provider | Host requirements and behavior |
| --- | --- |
| Codex | App Server, tested with CLI 0.177.4. Starts read-only. Set `THURM_MANAGED_CODEX_WRITE=1` to allow sandboxed workspace edits and commands without individual prompts. Review escalation requests carefully. Supports steering, plan mode, effort, images and questions. |
| Claude | Node 22 or later, Claude CLI 2.1.346 and `@anthropic-ai/claude-agent-sdk@0.3.346`. Requests approval for Read, Edit and Write. |
| OpenCode | Node 22 or later, CLI 1.19.6 and `@opencode-ai/sdk@1.19.6`. Uses an authenticated loopback server and asks for reads and edits. Model IDs use `provider/model`. Displays the final response. |
| Pi | RPC, tested with 1.10.0. Chat and steering with tools and extensions disabled. |
| ACP | Set `THURM_ACP_COMMAND` to a JSON array such as `["/opt/bin/agent","acp"]`. Use an agent configured to request permission before tools and disable automatic project hooks. The agent enforces its own policy. Resume requires loadSession support. |

For Claude and OpenCode install the SDK separately and set `THURM_MANAGED_NODE_MODULES` to the absolute host node_modules directory. Model names, skill references and slash commands depend on provider support. A reference in a prompt does not upload a file. Only attach images to a provider offering that control.

## Transfer a turn or delegate work

Choose **Continue** to switch sessions in the current thread, **Review** for a separate review, **Fork** to branch at a selected event or **Delegate** to send only the task instructions. Read the outgoing text and omissions before committing. Filters can miss credentials in prose. Historical messages may contain misleading instructions. A transfer starts a fresh session and excludes raw tool state and attachments.

A shared checkout exposes local changes and untracked files. Avoid simultaneous edits. A local detached worktree starts at the reviewed commit and excludes uncommitted files. Keep the checkout path from the preview. Review changes there before integrating them. Cancellation and thread deletion preserve populated worktrees.

```sh
thurm chat start --pane 42 --provider codex 'Review the parser'
thurm chat page THREAD --follow
thurm chat preview THREAD --seq 12 --mode delegate --provider codex --isolation worktree 'Check boundary cases'
thurm chat commit PREVIEW_ID
thurm chat tasks THREAD
thurm chat result TASK_ID
```

Substitute the actual pane, thread, latest sequence and returned IDs. Use `-` to read sensitive instructions or answers from stdin. For scoped delegation use `thurm mcp --pane 42 --delegate-from THREAD --delegate-provider codex`. This session exposes task tools for its own children. See `thurm skill show` for retries and cancellation.

## Recovery and rollback

Closing a view stops polling. Use Stop to interrupt work. The first accepted decision wins. After a connection loss, inspect the transcript before retrying. Reuse the same operation ID and input within 15 minutes. A daemon restart can leave delivery uncertain. Thurm does not automatically resend interrupted turns.

By default daemon history is in memory. Set `managed_persist = true` for an encrypted host journal. Its expiration is checked on load after 30 days without a save. Missing keys or invalid ciphertext block access. The ordered root list is bound to the journal. Before changing it, stop the daemon and archive the managed-chat directory in its state directory or restore the original settings. Provider-native histories have separate retention. Deleting a thread does not delete those histories.

The daemon retains up to 24 threads with up to 1,024 events or 128 KiB per thread. It permits eight active turns and stops turns after an hour. Delete linked children first when making room. Set `THURM_MANAGED_PAUSED=1` on the daemon to block new turns while keeping access to retained history. Clear the root list and restart to disable managed chat entirely.

For an offline integration check, build the debug binaries with `cargo build --locked -p thurm-cli -p thurm-daemon` and run `python3 scripts/test-managed-chat.py`. The script uses a disposable daemon and scripted ACP peer.
