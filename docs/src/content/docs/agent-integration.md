---
title: Agent reporting and diagnostics
---

Use `thurm agent explain --pane ID` to inspect an agent. Add `--json` for structured output. The result contains the foreground process and arguments, the state source, matched detection rules, recent screen text, and the idle threshold. Screen text can contain private data. The command reads the current screen at the time you run it.

The state source is `program-status`, `report`, `hook`, `notification`, `ai`, `screen-and-activity`, or `none`. A program status record overrides every other source. A foreground report or hook overrides screen rules. When a report overrides the screen rules, the listed rules still show which screen patterns match.

## Program status (OSC 7501)

Any program can report its own state with the [Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status). The program writes an escape sequence to the terminal. It needs no Thurm command, no socket and no process checks, so it also works over ssh and for programs that are not agents.

```sh
status() {
  printf '\e]7501;state=%s:app=sync:msg=%s\e\\' "$1" "$(printf '%s' "$2" | base64 | tr -d '\n')"
}
status working "Syncing photos"
rsync -a ~/Photos backup:/photos && status done "Photos synced" || status error "rsync failed"
```

Thurm answers the feature query `OSC 7501 ; ? ST` with the states and kinds it accepts: `OSC 7501 ; ?:states=idle,working,done,blocked,error:kinds=permission,question,auth ST`. The states map to agent states: `idle`, `working`, `blocked` (needs input), `done`, and `error`. The pane shows the most urgent record. The order is blocked, error, working, done, then idle. Among records with the same state, the latest report comes first. `app` names the program, or a built-in agent by kind or name, such as `claude` or `claude-code`. `msg` becomes the status message and notification text. `progress` sets the pane's progress bar unless OSC 9;4 sets one. Records with an `id` and a `title` show as `title: msg`.

Working, blocked and idle records end at the next shell prompt (OSC 133;A) or when the pane's process exits. Done and error records stay until you focus the pane or type in it. A full reset (RIS) removes every record. `thurm info` lists the records under `programs`. Records send at most three notifications per pane in ten seconds.

## Report lifecycle state

Run reports on the host where the agent process runs. The process must belong to the target pane's foreground process group. The command uses `THURM_PANE_ID` unless you pass `--pane`.

```sh
thurm agent report --agent my-agent --owner-pid 1234 \
  --instance launch-unique-id --sequence 1 --status idle \
  --session-id session-42 \
  --resume-json '["my-agent","resume","session-42"]'

thurm agent report --agent my-agent --owner-pid 1234 \
  --instance launch-unique-id --sequence 2 --status working

thurm agent report --agent my-agent --owner-pid 1234 \
  --instance launch-unique-id --sequence 3 --status needs-input \
  --message 'Approve the file change.'

thurm agent report --agent my-agent --owner-pid 1234 \
  --instance launch-unique-id --sequence 4 --status done

thurm agent release --owner-pid 1234 \
  --instance launch-unique-id --sequence 5
```

Use the agent's PID for `--owner-pid`. Do not use the PID of the short-lived `thurm` command. Generate a unique instance ID when the agent process starts. Keep that ID and the agent kind for the life of the process. Sequence numbers start at one and must increase for every report and release. Allocate numbers before you send concurrent requests. The daemon rejects a duplicate or older number and does not change state.

The daemon binds the instance ID to the owner PID and to that process's start time. Another reporter cannot take the same active process group. A replaced or released instance cannot report again. Send the release before the agent process exits, while it is still in the foreground. After the owner leaves the foreground, its reports no longer change the pane. If the owner moves to another process group, the daemon releases the old instance. The daemon tracks public report ownership even when automatic detection is disabled. These checks prevent accidental stale reports. The local daemon socket is still a control interface for any process of the same user.

The supported states are `idle`, `working`, `needs-input`, and `done`. Report `working` when a new turn starts, and `done` when it finishes. Report `needs-input` when the agent needs a response. Public reports do not create one-click permission choices. Existing built-in `agent-hook` integrations still work. A public report has priority over legacy hooks in its process group.

Each new turn must start from `idle` or `done`. Repeated `working` reports update the
same turn. A transition from `needs-input` to `working` continues that turn.
`agent prompt` rejects a submission while the reported state is `working` or
`needs-input`. Sequence numbers order reports. They do not identify turns.

A report without a session ID keeps the existing ID. A report without a message clears the previous message. Resume arguments stay until the session ID changes, a new process replaces the reporting process, or the reporting process releases ownership. After a session ID change, report the full resume arguments again. A release ends reporting and returns the pane to automatic detection.

## Exact session restore

`--resume-json` is a JSON array that holds an executable followed by its arguments. You must also pass a session ID with this array. Arguments cannot contain control characters. The array can hold at most 128 arguments and 32768 bytes in total.

Thurm saves the session ID and resume arguments with the active pane. When `session.resume_agents` is enabled, a restore opens a shell pane and starts the reported command as a child of that shell. Thurm shell-quotes each argument. Thurm does not expand argument text or replace placeholders. Put the actual session ID in the argument array. The process inherits the saved working directory. If the resume command fails or exits, the shell and the saved history stay available. Automatic resume supports sh, bash, zsh, dash, ksh, and fish. For any other shell, Thurm keeps the pane open and shows that it skipped automatic resume. Without reported arguments, the configured resume rules apply.

After a cold restart, a restored agent process starts a new instance and reports again. An in-place daemon upgrade keeps reporting ownership, sequence numbers, and resume arguments while the agent process stays alive. Reports are limited to 4096 replaced instances per pane.

## Socket API

The public requests are `AgentReport`, `AgentRelease`, and `AgentExplain`. `AgentReport` takes a pane ID and an `AgentReport` object with the same fields as the CLI. `resume_argv` is the argument array. `AgentRelease` takes `pane`, `owner_pid`, `instance`, and `sequence`. `AgentExplain` takes `pane` and returns `AgentExplanation`.

`AgentReport` and `AgentRelease` return `Ok` on success and an error on invalid ownership, sequence, or arguments. Unlike the legacy hook command, they do not discard errors. Use a CLI and daemon from the same build for these requests.

See [Coding agents](/agents/) for permission policies, agent chat, the diff inspector, and `thurm mcp`. See [Plugins and scripting](/plugins/#the-lua-api) for the `thurm.agent.*` Lua helpers: `explain`, `page`, `pending`, `answer`, and `interrupt`.
