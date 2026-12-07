---
title: Sessions and the daemon
sidebar:
  label: Sessions
---

The app is a client of `thurmd`. The daemon owns shell processes, terminal state,
and the saved window, tab, and split layout.

## Quit, close, and restart

| Action | Result |
| --- | --- |
| Quit with `session.quit = "detach"` (default) | Shells continue to run in the daemon |
| Open the app again | The app connects to the existing session |
| Close a pane | Its process stops, unless Undo Close quarantined it |
| Quit with `session.quit = "terminate"` | Shells stop |
| Upgrade the daemon (`thurm daemon upgrade`) | Shells and scrollback continue |
| Reboot or restart the daemon | The saved layout returns with empty panes, and new processes start |

A disk snapshot cannot restore the memory of a stopped process.

Closing a pane or tab stops its process at once. If you close it with **Shell >
Undo Close** (**Cmd+Shift+T**) or `thurm close --undoable[=SECS]`, the daemon
quarantines the panes instead. The timeout is `1..=600` seconds, `120` by default.
Until it expires, `thurm undo-close` or **Cmd+Shift+T** brings the panes back with
their processes still running.

## Saved state

With `session.persist = true`, the daemon saves state under
`~/Library/Application Support/Thurm`. `THURM_STATE_DIR` overrides this directory.
The daemon writes a snapshot every 15 seconds by default. With the default
`session.persist_scrollback_encrypted = false`, a snapshot holds the layout and
each pane's working directory, command, and agent session. Scrollback stays in the
daemon's memory. `terminal.scrollback` sets its size, 10,000 lines by default.

- To keep scrollback across reboots, set
  `session.persist_scrollback_encrypted = true`. The daemon then encrypts pane
  scrollback with a key from the Keychain or keyring.
  `session.persist_scrollback_ttl_secs` limits how long it is kept: `86400` by
  default, `2592000` at most. Plaintext scrollback is never written to disk.
- Detached panes with no activity for `session.idle_suspend_secs` (`1800` by
  default, `0` turns it off) are parked. The daemon moves their scrollback to
  temporary files encrypted with AES-256-GCM until a client attaches to or
  focuses the pane.

An in-place upgrade passes every terminal to the new daemon in a file encrypted
with AES-256-GCM. The key is never written to disk. The new daemon reads it from a
pipe it inherits from the old daemon.

```sh
thurm save
thurm layout
thurm daemon status
```

`save` writes a snapshot now. `layout` prints the saved layout as JSON.
Set `session.persist = false` to disable persistence.

When `session.resume_agents = true`, restored panes can run configured agent
resume commands. This starts a new agent process. It does not recover the memory
of the old process. Hooks can provide session IDs so the command resumes a
specific session.

## Program resume (OSC 7577)

Thurm implements the [Program Resume Protocol](https://www.superlogical.com/rex/docs/build/program-resume),
`OSC 7577`. With it, a running program tells the terminal how to resume it after a
daemon restart or reboot.

Each pane gets a unique random `OSC7577_TOKEN` in its initial environment. Panes
running as `root` do not get one. A program proves that it belongs to the pane by
signing its reports. A report carries a SHA-256 `mac` over the report body and the
token, the owning `pid`, and a Unix timestamp, `time`, which must fall within a
60-second window.

On restore, Thurm runs the reported command itself, without shell parsing. Thurm
looks up a bare program name on the shell's `PATH`. It refuses a file that is
neither a binary nor a script with a `#!` line, and does not run it with `/bin/sh`.
The restored shell gets only a single-use ticket. Thurm's helper redeems the ticket
with the daemon over its socket to get the command, so no separate file carries the
command. The saved record itself is in the session snapshot, described below.

When a rule trusted the program by its executable, Thurm runs only a program found
in that executable's directory, and it does not search relative `PATH` entries. If
the command must start in a directory, Thurm enters that directory only while it is
still the one Thurm checked. How the command starts depends on where it ran:

- A program that was the pane's first process, with no shell, starts the same way
  again. Thurm starts it through a login shell command, without an interactive
  shell's startup files.
- A job of zsh, bash or fish with shell integration runs from the shell's own hook
  at its first prompt, after the startup files have run. The shell takes over when
  the job ends.
- Some shells have no shell integration hook: other POSIX shells, Bash with custom
  arguments, `zsh -f`, and `fish --no-config`. For these, Thurm types a fixed
  helper command at the shell's first detected prompt. It never types the
  program's arguments. If Thurm detects no prompt and the shell waits in the
  foreground, Thurm types the command after about 2.5 seconds. If anything was
  typed into the pane first, Thurm skips the resume. If a startup file is still
  reading from the terminal at that point, such as a `read` in `.profile`, the
  startup file gets the line, and the program is not resumed.

If `config.toml` fails to load when the daemon starts, program resume stays off
until it loads again. Thurm records each attempt before it starts the command. It
never retries a resume that failed or crashed. A pane whose record was already
tried starts a plain shell. If Thurm cannot record the attempt, it resumes nothing.
A record can also go unresumed because the program is not trusted, its directory is
gone, or the shell cannot run it. In each of these cases the pane restores as it
would without a record, with its command or `resume_agents`. Changing the resume
settings while a restored pane's shell is still starting cancels its resume. An
in-place upgrade also cancels it. The upgrade waits up to 5 seconds for restored
programs to resume. The new daemon does not resume the programs still waiting, and
their panes say so. If the upgrade fails, they resume as before.

With the default `session.resume_programs = "rules"`, Thurm resumes a command only
if it matches a trust rule and its owning process is not wrapped inside a sandbox
or another non-shell program. Built-in rules, enabled by
`session.resume_default_rules = true`, cover Claude Code, Codex, OpenCode, Pi, and
Antigravity. Add your own rules in `config.toml`:

```toml
[[session.resume_rules]]
name = "mytool"
command = ["mytool", "resume", "<id>"]
dirs = ["~/code"]
```

Prefer placeholders that accept only an identifier, such as `<id>`, `<uuid>`, or
`<oneof:…>`. Thurm checks a `<under:DIR>` path as a path. It does not check what
the program does with that path. Don't use it for an argument that the program
reads as commands. For example, Neovim's `-S` builds an Ex `:source` command from
its operand, so a reported name can carry extra commands.

A rule's `flags` lists options the report may add after `command`. Each of them
must have been given, with the same values, when the program was launched.
`preserve_flags` lists options that restrict the program. If the program was
launched with one of them, the report must carry every occurrence unchanged and in
the same order. Otherwise the program is not resumed. The Claude Code rule keeps
`--disallowed-tools`, `--tools`, `--permission-mode`, `--restricted`,
`--settings`, `--setting-sources`, `--mcp-config` and `--strict-mcp-config`. The
Codex rule keeps its sandbox and approval settings: `--sandbox`/`-s`,
`--ask-for-approval`/`-a`, `--config`/`-c`, `--profile`/`-p`. A flag listed in
both lists must have the same arity in both. This also applies to the
`preserve_flags` that an override inherits from a built-in rule. Conflicting
arities disable the rule and produce a config warning.

`path_flags` lists the flags whose value names a file. In the Claude Code rule
these are `--settings` and `--mcp-config`. An override keeps them and may add more.
A relative path in one of these flags, as in `--settings ./s.json`, names a
different file in every directory except the one the program was launched in.
Thurm does not know that directory, so it does not resume such a program. An
absolute path is accepted as given. `json_flags` lists the path flags that also
take inline JSON. Both path flags of the Claude Code rule do. Inline JSON is
accepted when it is a JSON object or array.

`session.json` holds each saved program encrypted with AES-256-GCM. The reported
resume command, its working directory, and the values restore checks it against
cannot be read in the file or in copies of it. If a record does not decrypt,
because the key is different or the file changed on disk, Thurm drops that record
and restores the rest of the session. From the original launch command line, Thurm
keeps only the options that rules check. It stores them as keyed digests of their
values (HMAC-SHA256), never the values themselves.
The key is kept outside the state directory, in the first of these that applies:

1. `THURM_KEY_DIR`, which must not be in the state directory.
2. With `THURM_STATE_DIR` set, the directory beside it with `-keys` appended. For
   `/srv/thurm/state` that is `/srv/thurm/state-keys`.
3. `~/Library/Application Support/Thurm Keys` on macOS and `~/.local/share/thurm/keys`
   elsewhere. If that directory would be inside the state directory, because
   `XDG_DATA_HOME` and `XDG_STATE_HOME` are the same directory, Thurm uses the state
   directory's `-keys` sibling instead.

Moving the state directory to another machine without the key restores the layout,
not the programs. Without the key, Thurm does not save programs for resumption. If
a rule now checks an option that the session did not record, Thurm does not resume
the saved program. If `settings.toml` cannot be read or parsed, or Thurm rejects a
program resume setting in it, program resumption is off until the file loads.

To disable a built-in rule, add an entry with its `name` and `enabled = false`. Set
`session.resume_programs = "all"` to trust any verified report from an unwrapped process,
or `"off"` to disable OSC 7577 resumption.

Rules can also remove flags, keep environment variables, and detect a foreground
process:

- `drop_flags`, `drop_value_flags`, `drop_prefixes`, `drop_value_prefixes`,
  `keep_flags`, and `replace_flags` remove or rewrite risky flags before a resumed
  command runs. They leave `preserve_flags` intact.
- `env_allowlist` keeps the environment variables it lists, or those with a safe
  prefix such as `LC_*`. Thurm always drops the variables that can hijack
  execution: `LD_*`, `DYLD_*`, `PATH`, `BASH_ENV`, `THURM_*`. It also drops
  variables that match the secret wildcards.
- `detect = true` with `resume_args` lets a rule build a resume command from a
  matching foreground process, even one that sent no OSC 7577 report.
  `session.resume_detect_foreground = true` turns this on globally.

To see the saved records and whether each is trusted, run `thurm resume` or
`thurm resume --all --json`. When you restore a session, you can also choose which
programs to resume in the macOS Program Resume Picker. The records hold the
programs' arguments. For that reason the daemon answers only a `thurm` command run
on the same machine by the same user. It does not answer the phone app, a tailnet
device, or a connection forwarded over SSH.

## Session replays (.cast)

To export a pane's redacted recording as an asciicast v2 (`.cast`) file, choose
**Shell > Export Session Replay…** or run:

```sh
thurm replay export --pane 7 -o session.cast
```

The daemon keeps a replay ring buffer for each pane. It holds up to `4 MiB` or
`16,384` events, and an export is capped at `16 MiB`. Thurm leaves out concealed
`SGR 8` text and input typed at a password prompt with echo off. It redacts common
secret patterns. It writes exported files atomically with `0o600` permissions and
`O_NOFOLLOW`.

## Daemon controls

```sh
thurm daemon start
thurm daemon upgrade
thurm daemon install-launchd     # macOS
thurm daemon install-systemd     # Linux
```

`install-launchd` installs a per-user LaunchAgent that starts the daemon at login.
Use `thurm daemon uninstall-launchd` to remove it. On Linux, `install-systemd`
writes and enables a systemd user unit, `~/.config/systemd/user/thurmd.service`,
instead. It also starts the unit when no daemon is running.
`thurm daemon uninstall-systemd` removes it. systemd does not restart the unit when
it stops, so after `thurm daemon stop` the daemon stays stopped until the next
login. Lingering, turned on with `loginctl enable-linger`, keeps the daemon running
after you log out. `install-systemd` warns when lingering is off. See
[Linux server](/linux-server/).

`upgrade` replaces an older daemon with the installed binary. Compatible versions
pass terminal state and open process handles to the new daemon, so programs keep
running. An older daemon without this protocol needs a restart, and a restart
cannot keep running processes.

`thurm daemon stop` stops the daemon and its running session. Save your work
before you use it. Do not use it as the first step to fix a display problem.

The default socket is `/tmp/thurm-UID/thurmd.sock`. `XDG_RUNTIME_DIR` replaces
`/tmp`. `THURM_SOCKET` overrides the whole socket path. The app and CLI must use
the same path to control the same daemon.
