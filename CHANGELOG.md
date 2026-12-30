# Changelog

## v0.42.2 - 2026-12-30

This release fixes a bug that hid panes on a host used only from a remote desktop app. Pane commands now reach that remote app.

### Fixes

- The commands `new-tab`, `split`, and `launch` now show panes in the remote desktop app when no Thurm window is open on the host. Before, the pane stayed hidden until the remote app connected again.

## v0.42.1 - 2026-12-30

This release fixes a bug where the `thurm` command started the wrong Thurm app. The CLI now starts only the app that contains it.

### Fixes

* `thurm new-tab` and other window commands start only the Thurm app that contains the CLI. Before, they could start another Thurm.app on the Mac and replace your daemon with its build.

* A CLI installed outside the app, such as from a Nix profile, starts no app. The pane is still created, and the command reports that it cannot be shown.

## v0.42.0 - 2026-12-29

Release 0.41.0 lets paired phones receive push notifications without extra setup. It also fixes agent resume on restore when a folder path uses a symlink.

### New features

- Paired phones can now register push relays by default. To turn this off, set `[push] enabled = false` in `config.toml`.

### Fixes

- Agent resume on restore no longer guesses wrongly when a folder is reached through a symlink. The daemon now compares resolved folder paths instead of raw text.

## v0.41.0 - 2026-12-28

This release adds peer-to-peer phone and remote access, a native Agent Chat, and new terminal tools. It also fixes Codex, shell, and port forward problems.

### New features

- Iroh adds a peer-to-peer QUIC transport. Enable it with `[iroh.listen]` and manage it with `thurm iroh` commands.
- `thurm remote add --iroh` adds a remote that connects over Iroh. The remote needs no SSH host.
- `thurm-iroh-relay` runs a self-hosted relay with access control. Run `thurm iroh relay-check` to test it.
- Pair an iPhone or iPad from the Mac with one scan and one click. The Mac asks before it allows access.
- `thurm pair` pairs a phone from the terminal with one scan. It asks before it writes any key.
- Pairing codes are short now. The phone gets the other setup details over the connection.
- If your relay refuses a new code, the code uses public relays. Add the phone's Iroh ID to your relay allowlist afterward.
- The browser client connects over Iroh when the URL has an `#iroh=` fragment.
- Iroh uses the X25519MLKEM768 post-quantum key exchange when both peers support it.
- `thurm ios run`, `publish`, `list`, and `remove` install iOS builds on a phone through Thurm. Set `[ios] manifest_url` to allow installs.
- `thurm open` forwards OAuth callback ports from a remote host. Sign-in links work without manual forwards.
- Drop files or folders on a pane to upload them to the shell directory. The pane header shows progress.
- `thurm://session` links open a pane. Copy Session Link copies one.
- Close Port Forward is available in the command palette.
- Agent Chat opens first on capable hosts. It remembers the provider you choose for each host.
- Codex Full Access is available when the host owner allows it. Standard access stays the default.
- Agent Chat can start a new agent in a pane, optionally in a new Git worktree.
- `thurm acp` and `thurm plain` start ACP agents. Opt-in shell wrappers provide the same commands.
- Antigravity is found on the host and runs over ACP.
- Chat and Terminal share one conversation per agent. `⌘J` shows a terminal drawer under Chat.
- Follow-up prompts queue by default. You can reorder, pause, or steer them.
- Agents that need input move to the middle of the window. `⇧⌘U` peeks at the agent that waited longest.
- Floating panes sort by urgency. Permission requests appear first.
- Claude Code permission prompts show the exact request. `[agents.policy]` rules can allow or deny it natively.
- Plugin blocks are full-pane Lua views. They support tables, tabs, code, diffs, and inputs.
- `thurm emit` writes rich cards into scrollback. Outside Thurm, it writes plain text.
- Command lenses show a table or summary for finished commands. Raw output stays one click away.
- Mobile clients show typed characters before the host echoes them.

### Fixes

- Port forwards open their listener again after iOS removes it.
- Agent hooks stay in their pane when a nested terminal or fish runs them.
- Codex hook installs keep trusted commands and do not ask for new trust at startup.
- Codex started from Chat keeps its hooks in its own pane.
- Clipboard shims stay first on PATH after prompt hooks reset it.
- The first Codex prompt in a new pane no longer shows an error when it succeeds.
- Codex completion previews no longer block the next prompt.
- Codex exec activity shows the command, failed exit codes, and changed files.
- Repeated Antigravity calls count as one turn.
- Chat finds providers and SDKs under launchd.
- Interrupts are rejected after the selected turn ends. Stop no longer reaches a new turn.
- Handoff history keeps the first request and the latest turns.
- Client response callbacks no longer deadlock when they take another lock.
- Local Mac installs use Xcode linking.
- Linux musl builds compile again.
- Iroh drops a pooled connection when its hello fails, so reconnects are faster.
- Chat controls return after a confirmed session resume.

### Other changes

- Agent transcripts stream within 50 ms of a write.
- Git and process probes use less CPU on macOS.
- Terminal parsing, search, and block tracking are faster.
- Web terminal scrolling and chat rendering are faster.
- Agent Chat trims old history without a full rebuild.

## Unreleased

### Breaking changes

- Removed the parallel managed chat stack (`thurm chat`, managed daemon threads, and managed chat views) in favor of terminal-native agent chat. New builds cannot open old managed threads, and starting an agent in a terminal pane does not import managed transcripts.
- Terminal handoffs on macOS and the CLI now read only the latest transcript page (up to 40 items), and `thurm task handoff --review-history` reviews that page without fetching older pages.
- Before upgrading from a managed-chat build, finish or stop active turns and save needed transcripts privately with the old CLI (`thurm chat list` and `thurm --json chat page THREAD --after SEQ` until `more` is `false`). Save memory-only threads while the old daemon is still running because they disappear on a full restart.
- Persisted encrypted journals (`managed-chat/state.seal` in the daemon state directory) are left untouched on disk and not deleted on startup. To recover a persisted journal later, preserve the encrypted state file, original keyring key, state path, trusted-root config, and a compatible old build (subject to the old journal's expiry behavior).

## v0.40.0 - 2026-12-10

This release lets you open remote folders in local Zed. It also adds pane drag handles and fixes macOS crashes, memory leaks, and accessibility issues.

### New features
- Run `zed .` in a remote pane to open that folder in Zed on your Mac. Run `thurm remote doctor` to add the `zed` shim.
- Hover a pane header and drag its handle to swap panes. Drop on a pane edge to split that pane.
- The Tasks and Inspector sidebar now opens and closes per tab. Each tab keeps its own mode and pinned list.
- Short horizontal cursor moves no longer show a trail. Set `cursor.shader_min_distance` to `0` to show a trail on every move.

### Fixes
- Thurm no longer quits with SIGPIPE after sleep or wake on macOS.
- Remote panes reconnect about 70% faster after sleep or wake. Remote work resumes sooner.
- Display links, observers, and caches now release when panes and windows close. Memory use stays lower over time.
- VoiceOver reads the selected terminal text and the correct pane name.
- The Edit menu includes Undo, Redo, and Cut. `⌘W` closes the pane or window that has focus.
- File open and save dialogs now appear as sheets on their window. They no longer block other windows.
- Settings and Pair iPhone controls have clearer labels for VoiceOver and Voice Control.

### Other changes
- Agent chat, the attention inbox, and the inspector redraw less often.
- Font and theme pickers no longer lag when the pointer moves over them.

## v0.39.0 - 2026-12-08

Thurm now has a new padding extend style. It stops edge highlights from spreading over large top and bottom insets.

### New features

- Adds the `dominantBackground` value for `PaddingExtendStyle`. It fills the outer padding with the dominant background color of the grid. Cursorline and statusline highlights no longer stretch across large top and bottom insets.

## v0.38.1 - 2026-12-08

This release fixes `Cmd+C` in terminal apps and speeds up SSH reconnects after macOS sleep.

### Fixes

- Apps that use the Kitty keyboard protocol, such as Codex, now receive `Cmd+C` when no native selection exists. Before, `Cmd+C` did nothing in these apps.
- Thurm reconnects SSH remote hosts faster after macOS wakes from sleep. Before, reconnects stalled for 10 to 120 seconds.

## v0.38.0 - 2026-12-07

This release adds Agent Chat, a permission dock, a policy engine, and direct SSH and Mosh hosts. It also fixes clipboard, PATH, and Git safety problems.

### New features

- Agent Chat is a new, opt-in view for agent panes, with inline image previews. Set `[agents] default_view` to `chat`, or press `⇧⌘M`, to use it.
- The permission dock shows the exact command or path an agent asks to run. You can allow, deny, or interrupt the agent there. Press `⌘⇧I` to open the Agent Attention Inbox for all hosts.
- `[agents.policy]` sets rules that allow, deny, escalate, or ask for agent tool calls. Use `thurm agent audit` to read the log of policy decisions.
- The Diff tab in the right inspector shows git changes and draws only visible rows, so large diffs stay fast. Select a file, hunk, or line range to send it to the agent as a review comment.
- Use `thurm task` to run an agent in its own git worktree or jj workspace. Use `thurm task compare` to view several agents side by side and merge the best result.
- Direct SSH and Mosh hosts connect without Tailscale. Add one with `thurm remote add --direct` or in the Remote Hosts settings.
- Use `thurm wireguard` to manage profiles. Mosh works over WireGuard, `thurm remote doctor` checks OpenCode, and the `[wireguard.listen]` listener restarts cleanly on the same port.
- Thurm finds hosts on your tailnet with `thurm remote discover`. Hosts can also share a signed host book between your devices.
- A browser pane shows a web page beside your terminal, and remote dev servers open through an automatic tunnel. Control it with `thurm browser` or the `thurm.browser` Lua functions.
- Each semantic command block has a sticky header, fold, pin, and Send Failure to Agent actions. Settings in `[terminal]`, such as `command_blocks_gutter`, change how blocks look.
- Set `[ai]` to use Apple Intelligence, Ollama, MLX, or an OpenAI-compatible server. `thurm replay export` saves a pane as a redacted `.cast` file that starts at the first output.
- Set `enabled` in `[daemon.persistent_scrollback]` to keep scrollback across a reboot, encrypted with a Keychain key. After a reboot, a picker lets you choose which programs to resume.
- `thurm mcp` runs a Model Context Protocol server for agents, over stdio or a loopback HTTP port. It lets agents use panes, todo lists, diffs, ports, and browser pages in one workspace by default.
- Plugins can show badges in the pane header and sidebar, and inspector panels. The `thurm.ui` Lua helpers build them.
- `thurm share create` makes a guest link for one pane or a workspace. Guests can view the pane in a browser, and you approve any request to control it.
- The web client adds clickable links, Copy Mode, scrollback search, a font popover, and light and dark theme sync. It also adds layout controls for splits and tabs.
- thurm-nvim syncs Neovim tabs, splits, and window moves with Thurm. Neovim splits open as native Thurm panes.
- The sidebar is compact and lists all hosts by default. Set `window.sidebar_compact` and `window.sidebar_by_host` to `false` to change it.

### Fixes

- Git safety checks no longer fail on clean repos when Thurm starts from the Dock.
- Thurm finds `git` and `jj` from your login shell PATH, including Nix and Homebrew, when it starts from the Dock.
- Copies from SSH sessions reach the desktop clipboard when the remote host runs macOS. `pbcopy` and `pbpaste` work on macOS hosts.
- Pi copies reach attached Thurm clients. Thurm sets `PI_CLIPBOARD_OSC52=1` when `terminal.osc52` allows copy.

### Other changes

- The documentation covers the features in this release.
- The documentation site uses the new thurm.rs theme and plain language.

## v0.37.0 - 2026-12-06

This release adds userspace WireGuard tunnels, Vim-style Copy Mode, `thurm migrate`, and a Diagnostics window. It also improves Settings and fixes macOS shortcuts, Program Resume, and concurrency races.

### New features

- Adds in-app WireGuard tunnels (`[wireguard.<name>]`) that connect remote hosts without a system VPN profile or root access. Includes a Settings tunnel manager for `.conf` imports, Add Host tunnel selection, and redacted secrets in settings output.
- Adds the `ssh_agent` setting and `thurm remote forward NAME --ssh-agent`. Hosts can use a password manager or hardware SSH agent.
- Adds Vim-style Copy Mode (`Cmd+Shift+C`) with motions, visual selections, and scrollback search.
- Adds key sequences (such as `ctrl+a>c`) and modal keymaps for Lua plugins.
- Adds a Shortcut Recorder in Settings to record shortcuts and key sequences with the keyboard.
- Adds Undo Close with `Cmd+Shift+T` and `thurm undo-close`, backed by daemon support so closed panes or tabs stay available briefly.
- Adds Tab Tear-Off, per-tab mute, and Mark as Unread. Drag a tab out of the tab strip to open it in a new window.
- Adds a menu bar mode (`window.app_icon_visibility`) and an active-agent menu in the Dock and menu bar.
- Adds a Diagnostics Inspector under Help. Copy Debug Info produces a report with private host names and secrets removed.
- Adds `thurm migrate` to import fonts, colors, settings, and keybindings from Ghostty, tmux, WezTerm, Kitty, iTerm2, Alacritty, and Zellij (previewed by default unless `--apply` is passed).
- Adds `thurm open` and `thurm.ui.open`. Links and files open on your Mac, even when the pane runs on a remote host.
- Adds AppleScript commands, App Intents for Shortcuts, Finder Services, and Continuity Handoff from Mac to iPhone and iPad.
- Adds Program Resume v2, removing risky flags from restored commands and detecting foreground programs.
- Adds animated row reflow on window resize (`smooth_resize`), rounded selection corners, copy pulse (`copy_pulse`), and `[colors] linear_blending`.
- Adds cursor trail shaders (`[cursor] shader`) with nine effects.
- Adds encrypted temporary storage for idle pane scrollback (`[session] idle_suspend_secs`).
- Adds font thickening on iPhone and iPad so text matches the desktop app more closely.
- Adds idempotency keys for pane creation so retries after a lost connection never create duplicate panes.
- Teaches coding agents to use `thurm todo` for multi-step tasks via the updated session context.
- Redesigns Settings in the macOS System Settings style with Back/Forward navigation, Spotlight search, active-theme colors, and a live Theme Tweaker.

### Fixes

- Fixes a bug where pressing lowercase `f` toggled Full Screen (`Ctrl+Cmd+F`).
- Fixes `Cmd+Shift+C` so Copy Mode starts even when focus is outside the terminal.
- Fixes a stray line in the collapsed sidebar title bar that overlapped the pane header icon.
- Fixes the copy pulse so it shows on text after the selection clears.
- Fixes Program Resume detection for Python installed from the macOS Framework.
- Fixes a race in remote pairing where concurrent edits to `authorized_keys` could overwrite each other or remove a live lock.
- Fixes a race in user shell and user name lookups in the daemon and CLI.
- Fixes Settings delays by opening faster and loading font and theme lists in the background.
- Fixes helper commands that waited until timeout after exiting.

### Other changes

- Adds automatic signing identity selection to `macos/build.sh` so local builds keep macOS permissions after a rebuild.

## v0.36.0 - 2026-12-05

This release shows sidebar usage limits in a compact form. It also fixes blank terminal panes after switches and wake events.

### New features

- The macOS sidebar shows usage limits as one row of provider badges. The row uses less space than the old footer.
- Each enabled provider has one badge. The ring shows the quota left. A warning color marks low quota, and a dot marks stale or failed data.
- Hover over a badge to open the usage card. Click a badge to pin the card open.
- The usage card shows each limit window with a progress bar and a reset countdown.
- The usage card shows an update age for each provider. Click Refresh to update the usage data.
- The usage card does not take keyboard focus. Typing continues in the terminal.
- Click outside the card, press `Escape`, or collapse the sidebar to close the card.

### Fixes

- Terminal panes no longer show a blank background after tab switches, workspace switches, or notification clicks.
- Terminal panes redraw after the Mac wakes from sleep, the active Space changes, or a window is restored from the Dock.

## v0.35.0 - 2026-12-05

This release adds a todo checklist, remote plugin support, and theme-based icons. It also fixes blank panes and clipboard copies for desktop apps on the tailnet.

### New features

- Adds a native todo checklist for agents and users, with a drawer in the macOS app and web client. Agents learn to use `thurm todo` from the thurm skill.
- Adds plugin actions over SSH and Tailscale. Focused remote panes show that host's plugin actions in the Command Palette.
- Adds the Leaf plugin, which is built in and turns on when the `leaf` binary exists. Cmd-click opens web links in the browser, and Cmd-Option-click opens them and file previews in Leaf.
- Adds `colors.theme_icons`, which is on by default. Shell and process icons now use the colors of the active theme.
- Removes the divider lines beside the sidebar and adds Antigravity (`agy`) usage limits. Set `window.sidebar_usage_agy` to `true` to show them.
- Adds more detail to Live Activity updates, such as branch, diff counts, progress, and turn time.
- Plugins can now accept typed text in a pick and use search text and action keywords. Plugins can also remove actions with `thurm.unaction`.
- Adds smoother scroll for full-screen terminal apps on iOS. The macOS app does not change.

### Fixes

- Panes no longer stay blank until you type after resize, sidebar, or window changes.
- Panes no longer stay blank after a notification click or on the first draw with Display P3.
- Desktop apps attached over the tailnet again receive clipboard copies from the host. Copy-on-select and OSC 52 copies now reach them.
- Mobile apps now receive plugin action updates after they connect.
- Nix package builds no longer fail on the bundled Leaf plugin.

## v0.34.1 - 2026-12-04

This release gives thurm TLS connections a hybrid post-quantum key exchange. No action is needed to keep working.

### Other changes

- thurm now uses the `aws-lc-rs` crypto library for its TLS connections. The new library helps protect data against future quantum computers.

## v0.34.0 - 2026-12-03

Thurm adds per-device push rules, opt-in mobile features, and Direct SSH login. It also fixes layout sync on macOS and display flashes in multi-pane tabs.

### New features
- Add per-device push rules. You choose which alerts each device gets: permission, needs input, done, or error.
- Add push-to-start live activities. A device with `push_to_start` enabled gets a live activity when it is not connected.
- Add opt-in mobile clipboard delivery. OSC 52 copies and clip-spool content reach mobile clients that opt in.
- Add file transfers for mobile apps over SSH and tailnet connections. The app can upload and download files.
- Add port forwarding for mobile apps. The app can open and close forwards to remote ports.
- Add opt-in mobile extension UI and forwarding. Trusted mobile clients use these features only when they opt in.
- Add Direct SSH password login and imported private keys. Key inspection shows the fingerprint before you connect.
- Add `ssh_compression` for Direct targets. You control compression for each Direct connection.
- Add Tailscale SSH login without a key. Check URLs open during sign-in, and you can cancel the sign-in.
- Add `connect_fd` and `connect_stream` for SSH and Direct connections. Connections can use an existing stream socket.
- Add scoped git diffs and commit history. Clients can show the working, staged, unstaged, or commit diff.
- Keep pane shell titles for clients that opt in to `pane-titles`. The macOS app reads the shell title.
- Add extended permission actions. You can allow for a session, deny, or deny with a reason.
- Add `InterruptAgent`. Clients can stop a working agent in a pane.
- Export `thurm_connection_id` in the C API. Callers can read the ID of a client connection.

### Fixes
- Passive UI monitors no longer change a remote layout. Only desktop windows that are open receive UI requests.
- Remote host layouts sync both ways across splits and floating panes. Panes stay in their tab after a reconnect or restart.
- Mobile connections no longer stall when a pane opens or replays. Keepalive runs on mobile connections.
- Key input no longer waits for output from background panes. Multi-pane tabs stay responsive while output runs.
- Multi-pane tabs no longer flash black after a command runs on macOS.
- External layout updates no longer take size ownership from another connected client.

### Other changes
- Refine the compact sidebar rows and pane icon tiles on macOS. Selected titles keep a regular weight.
- Log relay and DERP changes from the tailnet node to the daemon log. Routine messages are rate-limited.
- Run async FFI requests on a worker pool. The library no longer starts a new thread for each request.

## v0.33.0 - 2026-12-01

This release adds OpenCode support and faster remote reconnects. It also removes the upload approval window and lowers input and rendering delay.

### New features

- OpenCode is now a supported agent. Run `thurm hooks install` to add the managed plugin.
- Agent panes now show whether the agent waits for permission, a question, or authentication. Notifications and the Dock badge use this wait kind.
- Reconnects to remote panes now receive only the output that was missed. Thurm no longer downloads a full screen snapshot.
- Large clipboard data now moves in chunks. Multi-file uploads to remote panes now use four parallel streams.
- Drag and drop and `Cmd+V` start remote uploads without an approval window. The menu and Command Palette have Insert Files and Insert Photos actions.

### Fixes

- Nested `agy` subagents no longer change the title or state of the parent pane.
- Large clipboard transfers no longer delay other clipboard requests. Clipboard read requests from remote programs now reach only the verified Thurm app.

### Other changes

- Terminal rendering has less delay and uses less CPU. Idle windows wake up less often.
- Typed keys reach the shell with less delay. Idle scrollback is compressed to save memory.
- Remote connections open faster. Thurm now closes dead remote connections after the Mac sleeps.
- Remote traffic now uses three priority lanes. Slow clients are disconnected when their queues fill.

## v0.32.1 - 2026-11-30

This release fixes the macOS app build with Swift 6.3. Release builds for macOS complete again.

### Fixes

- The macOS app compiles with Swift 6.3. Before this fix, the macOS release build failed.

## v0.32.0 - 2026-11-30

This release fixes security and crash bugs in the daemon, the macOS app, and the terminal engine. It also adds a v2 request signature for push relays.

### New features

- The daemon adds a v2 HMAC signature to push, activity, and read requests. Push relays can check the request method and path. The v1 signature still works.

### Fixes

- The daemon no longer runs commands from git config or tab completion. Fish arguments are now quoted safely, which blocks shell injection.
- Kitty graphics now stay within a GPU memory limit. Image downscales no longer show mixed frames.
- The daemon denies requests when an authentication check fails. Only a local peer can run commands such as `SetSetting` and `Shutdown`.
- SSH and tailnet connections check host keys and access more strictly. Tailnet gateways close browser sessions when a node stops.
- Shell escaping is stricter, and phone pairing writes `authorized_keys` more safely. The app accepts only `http` and `https` auth URLs.
- Concealed text no longer appears in captured output or search results. Lua sleep calls with large values no longer crash the Lua thread.
- A remote tunnel no longer hangs when it closes.
- The daemon closes clients that do not send `Hello` within 15 seconds. It also limits active clients to 256.
- A cryptography library now uses a version with a fix for a known scalar multiplication bug.

### Other changes

- The daemon is split into smaller modules. Each relay now has its own push worker, so one slow relay no longer delays others.
- The config crate is split into smaller modules. Behavior does not change.
- The macOS UI code is split into state models and coordinators. Behavior does not change.
- The macOS app now uses Swift 6 strict concurrency checks. Private AppKit calls are isolated behind one adapter.
- The agent guide now describes security, concurrency, and workflow rules.

## v0.31.1 - 2026-11-29

This release fixes programs in Thurm panes losing access to devices on the local network.

### Fixes

- Programs in panes can reach the local network again after you update Thurm. If a daemon was already running, quit Thurm, run `thurm daemon stop`, and open Thurm.

## v0.31.0 - 2026-11-28

This release adds a structured view for agent sessions. You can read agent chats and git diffs without resizing the terminal.

### New features
- The daemon now shows the chat of Claude Code, Codex, Pi, and Antigravity sessions in a structured view. It also shows the git diff of the repository, and the terminal size stays the same.

## v0.30.0 - 2026-11-28

Thurm 0.29.0 adds a compact tab mode to the macOS sidebar. It also fixes emoji widths and speeds up scrolling in the terminal.

### New features
- Thurm adds a compact tab mode to the macOS sidebar, so you see more tabs in less space. Select View > Compact Tabs, or set `window.sidebar_compact` to `true`.

### Fixes
- The terminal engine, libghostty-vt 1.0.2, now shows skin tone emoji at the correct width. Scrolling is also faster in margins and scrollback.

## v0.29.0 - 2026-11-27

This release restores programs after a restart when they report how to resume. It also fixes copy, keypad, shell trace, and mobile behavior.

### New features

- Thurm restores programs after a restart when they report how to resume (OSC 7577). Set `session.resume_programs` to `off` to keep the previous restore behavior.
- The mobile app reconnects after a network change and times out stalled SSH connections. Closing a mosh pane now ends its session on the host.

### Fixes

- Two phones with the same name now both get push notifications. A follow update no longer overwrites a Live Activity permission prompt.
- Copies blank concealed text, such as a hidden password, instead of copying it. Keypad keys now send the correct codes under the kitty keyboard protocol.
- The shell token no longer appears in trace output from zsh, bash or fish.

### Other changes

- The Metal renderer uses less GPU memory for large Kitty images on iOS. It retries failed GPU allocations on the next frame.

## v0.28.0 - 2026-11-25

This release makes the macOS app switch workspaces and tabs faster. It also adds icons for remote hosts and fixes LAN access on macOS.

### New features

- You can set an icon for each remote host with the `icon` field in `[[remote]]`. When you click an agent notification, Thurm focuses the correct pane in All Hosts mode.
- Thurm switches workspaces and tabs faster in the macOS app. `Cmd+1…9` now switches to tabs across all workspaces in All Hosts and All Workspaces views.

### Fixes

- Connections from Thurm shells to LAN hosts no longer fail with `No route to host` on macOS 15 and 26. The `thurmd` daemon now runs in a helper app that macOS can grant local network access.

## v0.27.0 - 2026-11-22

This release gives automatic session titles to Pi and Antigravity sessions. Titles work with and without on-device AI.

### New features

- The new `thurm agent title` command sets the title of the current session. Pi and Codex use it to name their session once the task is clear.

### Fixes

- Pi and Antigravity (`agy`) sessions now get automatic titles. Agent hooks also match the foreground agent behind PTY proxies such as `atuin` and `script`.

## v0.26.1 - 2026-11-22

This release updates the embedded thurm skill guide for coding agents. The guide now shows how to delegate work to subagents.

### Other changes

- The skill guide now tells you to launch worker agents interactively, not in print mode (`-p`). Pass non-trivial task briefs through a file path.
- The skill guide now describes a parallel subagent workflow. Each task uses one `git worktree` and one background tab.
- The skill guide now explains first-run folder-trust prompts. It also warns that `thurm wait --agent-free` can return immediately while a pane shows `NeedsInput`.
- The skill guide now lists managed hooks for Claude Code, Codex, Pi, and Antigravity (`agy`). It also documents `programs[0].message` in `thurm info --pane ID --json` and `thurm wall --on`.

## v0.26.0 - 2026-11-22

This release adds Pi and Antigravity CLI (`agy`) support to Thurm. Thurm now tracks the session state of both agents.

### New features

- Thurm adds managed hooks, skills, and pane icons for Pi and Antigravity. You can fork and restore Pi sessions, and restore `agy` conversations.

## v0.25.0 - 2026-11-18

Thurm 0.24.0 opens remote dev servers on this Mac and copies files to and from remote hosts. It also adds a sidebar list of tabs for every host.

### New features

- Remote hosts now carry byte streams through the daemon connection. Port forwards and file copies use these streams.
- Command-click on a link to a port on a remote host now opens a forward on this Mac. Set `forward_links = false` in a `[[remote]]` entry to open such links on this Mac.
- Drop or paste files on a remote pane to upload them to the host. Quick Look previews remote files, and their file links offer Download.
- Plugins receive port, upload and forward events. Plugins can also open and close forwards.
- Clipboard tools such as `pbcopy`, `xclip` and `wl-copy` on a remote host now reach the Mac clipboard. Run `thurm remote doctor` on a Linux host to install them.
- Run `thurm cp` to copy files between this Mac and a remote host. Run `thurm remote forwards` to list open forwards and their connections.
- The selected sidebar row and tab have a raised pill tinted from the theme background. It replaces the faint grey fill.
- `thurm remote add NAME ADDRESS` takes one address for an ssh or tailnet host. Thurm refuses an address that is already saved under another name.
- A hosts button in the sidebar lists the tabs of every host, each under its own header. Turn it on with View > Tabs by Host or `window.sidebar_by_host`. It is off by default.

## v0.24.0 - 2026-11-16

This release lets you run a command out of sight in a minimized card. You can also move the chips of minimized cards where you need them.

### New features

- Use `thurm new-float --minimized` to start a command in a minimized card, and `thurm float --minimize` or `--restore` to minimize or restore a pane. Drag a chip within its tab, or onto the sidebar to make it a tab, and it stays there.

## v0.23.1 - 2026-11-15

This release fixes two problems with held panes. Held panes now stay open after their command exits, and they no longer show a stale agent state.

### Fixes

- The macOS app keeps a held pane open after its command exits. Before, a pane started with `--hold` closed at once, so you could not read its output.
- A held pane no longer keeps its agent after the process exits. Finished or waiting agents no longer show on the Dock badge, hover card, or agent lists.
- The tailnet component now includes security fixes in its Go modules. The fixes cover compression, crypto, and networking packages.

## v0.23.0 - 2026-11-14

This release lets you preview a file path in Quick Look with one click. It is available in the macOS app.

### New features

- Press `Cmd+Option` and click a file path to open it in Quick Look. This is the same panel as the context menu. It also works on `file:` links, and dragging panes or floating cards still moves them.

## v0.22.0 - 2026-11-14

Thurm 0.21.0 lets plugins place the floating pane they open. Plugin actions also get more context, and a new example plugin previews files with Quick Look.

### New features

- A plugin sets `frame` or `cells` in `panes.open` to place the floating pane it opens. Older Thurm versions also need `float = true`, or they open a tab.
- Plugin actions get `ctx.selection`, `ctx.file`, and `ctx.remote`. A plugin can act on the selected text, the file under the pointer, or the remote host.
- `thurm.fail(message)` stops an action with a message. The user sees the message alone, without a file name and line number.
- The new `quicklook` example plugin previews a file in a floating pane. Press `cmd+y` to preview the selected file or the file under the pointer.

### Fixes

- `panes.open` no longer makes a pane when its target pane does not exist.
- Actions read the pointer position when they run. The `ctx.file` value is the file under the pointer at that time.
- `panes.open` falls back to a default float only for an app too old to place panes.

### Other changes

- The plugin guide documents pane placement and the new action context fields. The Lua types list them too.

## v0.21.0 - 2026-11-14

Thurm adds an extension API with actions, key bindings and events. Lua plugins and program plugins use it, and `thurm plugin` manages them.

### New features

- The daemon adds an extension API with actions, key bindings and events. Use `thurm action list` and `thurm action run` to call actions from the command line.
- The iOS app shows the time of each agent's last report. Agents appear in lists the same way as on the Mac.

### Fixes

- An idle agent that re-sends its terminal title no longer shows the status "Working". Writes that only set the title do not count as pane activity.
- The agent list shows a permission prompt first, even when the agent is Working or Idle. A prompt with no message shows "Needs permission".
- A Live Activity timer now counts from when the agent's status began. Before, it counted from when the update arrived, so it showed too little time.

## v0.20.1 - 2026-11-13

This release fixes a macOS crash. The app now stays open when you switch from the sidebar to native tabs.

### Fixes

- The app no longer crashes when you use View > Tabs in Sidebar (⌃⌘S) to switch to native tabs. The titlebar now updates in the correct order.

## v0.20.0 - 2026-11-13

This release gives you new ways to move, minimize and find panes. It also groups agents by status in the sidebar.

### New features

- You can minimize a floating pane to a chip from its header. Click the chip to restore the pane where it was.
- Hold Command and Option, then drag a pane. Drop it at a tab edge to give it half the tab. Press Esc to cancel. View > Move Pane to Edge gives the same moves in the menu.
- Set `font.style` to a face name, such as `Semi-Condensed`, for regular text. Bold and italic text then keep the same width. An unknown style leaves the font faces unchanged.
- Only Active Tabs groups agents by status: Needs input, Failed, Done and Working. Each agent that is not idle gets its own row.
- The Agents panel is removed. Old `window.sidebar_agents` settings still load. The `toggle_sidebar_agents` actions now toggle Only Active Tabs.
- Each agent row shows the activity text that the agent reports. The row also shows how long ago the agent last reported.
- Use the search picker to find workspaces, tabs, panes and agents.
- Use the Insert Path picker to add a file path to the terminal.
- Preview a file path in the terminal with Quick Look.

### Fixes

- Tabs from the CLI open in the workspace of their source pane.
- Background tabs and restored tabs keep their creation order.
- For agents whose hooks miss turns, the screen now sets the agent status.
- A finished turn's prompt no longer returns after Stop.
- Skill setup now copies skill files into place. Broken links are replaced by local copies.
- Split titles no longer start pane drags on hover. The titlebar still moves the window.

### Other changes

- The documentation covers minimized panes, edge moves and the activity list.

## v0.19.4 - 2026-11-10

Thurm now clears the Dock badge for a pane that you close. This release fixes a bug that kept a finished agent in the badge count.

### Fixes

- The Dock badge clears when you close a pane that ran an agent. Before this fix, a closed pane could come back and keep its finished agent in the badge count until you restarted the app.

## v0.19.3 - 2026-11-10

This release fixes notifications that stayed in Notification Center after you read their pane.

### Fixes

- Notifications now leave Notification Center after you read their pane. Before, program notifications, finished commands and failed commands could stay. The daemon now marks these as unread. The macOS app also removes notifications of panes on screen when focus changes.

## v0.19.2 - 2026-11-08

This release fixes the motion of the sidebar toggle. Panes keep their size during the slide and resize once it ends.

### Fixes

- The sidebar toggle uses the standard motion again. The Agents panel fold uses the same motion.
- Panes no longer resize before the sidebar slide. Text no longer wraps and fades in the middle of the slide.
- Full-screen programs no longer flash their old layout after a resize. The terminal holds the frame until the program redraws.

## v0.19.1 - 2026-11-07

This release updates the terminal engine to libghostty-vt 1.0.0. Your terminal sessions behave as before.

### Other changes

- Thurm now builds against libghostty-vt 1.0.0, the first release with a stable C interface. Styles, underline colors, and scrollback history keep working as before.

## v0.19.0 - 2026-11-07

This release adds tab history and a fold for the Agents panel. It also fixes how a pane clears its selection.

### New features

- Back (`Cmd+[`) and Forward (`Cmd+]`) move through the tabs you visited. The mouse back and forward buttons do the same, unless `window.mouse_navigation_buttons` is `false`.
- Click the Agents header to fold the panel and give the tab list more space. Use View > Collapse Agents to do the same from the menu.
- A client can claim panes, so that they keep its size. This helps the iOS app keep every pane on screen at its own size.

### Fixes

- A selection clears when you type, paste, or press Esc in a pane. The selection also clears in a pane where the program uses the mouse.

## v0.18.0 - 2026-11-06

Thurm now lets you pin tabs, move tabs between workspaces, and drag tabs into cards. It also fixes Neovim pickers, titlebar zoom, and pane borders in light themes.

### New features

- The sidebar menu has `Pin Tab` and `Unpin Tab`. Pinned tabs stay at the top of the sidebar in every workspace, even after a restart.
- `Move Tab to Workspace` sends a tab to another workspace on the same host. The tab keeps its splits, its cards, and its programs.
- Drag a tab from the sidebar onto the terminal area to make it a card. Drag a card header onto the sidebar to make it a tab again.
- The View menu and the command palette also offer these actions.
- The workspace button now opens a compact picker. Type a name or remote host to filter the list, or use the keyboard to choose.

### Fixes

- Neovim pickers no longer flash in the editor pane. A picker now appears in its card only after it is drawn.
- Double-click on the titlebar now zooms the window. The action follows the setting in System Settings > Desktop & Dock.
- Inactive pane borders stay visible in light themes. The border now shows on all four sides of the pane.

## v0.17.0 - 2026-11-02

This release gives you floating panes that open at an exact place and size. It also adds `thurm-nvim`, which runs Neovim in Thurm panes, and fixes macOS sidebar and resize problems.

### New features

- `thurm new-float` and `thurm float` now accept `--frame` and `--cells`. You can open or move a floating pane at an exact place and size.
- `thurm-nvim` runs Neovim with one Thurm pane for each of its windows. Buffers, registers, undo history and language servers are shared by all panes.
- Pickers in `thurm-nvim`, such as Snacks, open as floating cards. Focus moves into the card, so you can filter the list with the keyboard.

### Fixes

- The macOS sidebar no longer shows a strip of a different color at the edge of a pane. Terminal text resizes smoothly when the sidebar opens or closes.
- The New Tab button stays in the macOS toolbar when the sidebar is hidden. Before, it could move into the overflow menu.
- Command palette shortcuts on macOS now use the system font. Each modifier symbol has more space after it, so the shortcuts are easier to read.

## v0.16.0 - 2026-10-29

This release adds three sidebar settings to the macOS app. It also fixes agent icons behind PTY proxies, sidebar drawing for new tabs, and keyboard focus after a tab closes.

### New features

- Adds the `window.sidebar_group_by_repo`, `window.sidebar_all_workspaces` and `window.sidebar_active_only` settings. They change which tabs the sidebar lists. The selected row now uses a capsule in the theme's selection color.

### Fixes

- The sidebar shows the agent icon when `atuin pty-proxy` runs the shell. Before, it showed the shell icon.
- New tabs draw their sidebar at once. Before, the first frames listed only the new tab.
- Typing goes to the next tab after you close a tab. Before, keys went nowhere until you clicked the terminal.

## v0.15.0 - 2026-10-28

This release adds floating panes, which show a pane above the splits of a tab. It also compresses remote output and fixes input and connection problems.

### New features

- Floating panes: a pane can float above the splits of a tab as a card. Use View › Float Pane, the pane header button, or `thurm float`. Dock Pane puts the card back into the splits.
- Cmd+Option+Return opens a shell as a card on any tab, or shows and hides the cards.
- The `thurm new-float` command opens a pane as a card.
- The focus shortcuts now move to floating cards too.
- Right-click a link to choose Open Link or Copy Link. Open Link uses the same policy as Cmd-click.
- Copy Pane ID in the Shell menu copies a pane ID for use with `thurm --pane`.
- Remote clients, such as the iOS app and the web client, now receive compressed terminal output. This sends less data over the network.

### Fixes

- A click that closes the command palette no longer reaches the window below it.
- A click in a pane closes the tab-completion popup.
- ⌘1–⌘9 now work on keyboard layouts that need Shift for digits, such as AZERTY. Custom `[keybindings]` still apply.
- A program stopped with Ctrl+C no longer shows as working in the sidebar, even without shell integration.
- Busy remote connections, such as phones, no longer close while output flows. Only connections that send and receive nothing are closed.

### Other changes

- Building from source now needs Zig 0.17.
- The terminal engine, libghostty-vt, now uses a newer Ghostty version.

## v0.14.0 - 2026-10-27

Thurm now moves panes with a smoother, faster motion and a new `window.animation_speed` setting. A phone keeps the size of the pane it shows.

### New features

- Pane moves now use a critically damped spring. The default motion is faster than before, and zoom uses the same curve.
- The `window.animation_speed` setting adds `normal`, `slow` and `slower`. Use `slow` or `slower` for a longer motion.
- A pane shown on the phone keeps the phone's size. A layout change on the Mac no longer resizes it. A key press on the Mac takes the size back.
- The focus ring uses the theme's cursor color when the theme sets a distinct one. Themes without one keep blue.

### Fixes

- Pane moves no longer drop frames when the Mac is busy. The render server now plays each move, so the app does less work.

## v0.13.0 - 2026-10-24

This release adds an Agent Wall and an active pane border. It also fixes a bug that quit the app when a workspace lost its last tab.

### New features

- Thurm now shows a notice when the session daemon is an older build, locally or on a remote host. The notice offers a restart or an in-place upgrade, so new features work.
- Agent Wall moves every agent in a window into one grid tab, without a restart. Agents keep running and return to their tabs when you turn the wall off.
- A new option, `window.active_pane_border`, outlines the focused pane in the accent color. The option is off by default. It shows which pane has focus in a split tab.

### Fixes

- When a workspace loses its last tab, Thurm shows the most recently used workspace. Before, the app quit while other workspaces still had tabs.
- The sidebar tab shortcut, `⌘N`, now appears on the branch row only while Command is held. Long branch names use the full row width when the shortcut is hidden.
- `thurm send` now sends Enter as a separate write after the text. Claude Code no longer reads the Enter as a new line, so messages submit.

## v0.12.1 - 2026-10-24

This release fixes a macOS problem where clicks in the tab hover card did nothing.

### Fixes
- The tab hover card now takes clicks on its map and labels. Before this release, a click on a pane did nothing. Now, a click on a pane picks that pane.

## v0.12.0 - 2026-10-24

This release lets you go to a pane from the tab hover card on macOS. This release also fixes the pane header buttons and the mouse reports.

### New features

- The tab hover card on macOS now takes mouse clicks. A click on a pane in the map or the list selects its tab and focuses that pane.

### Fixes

- The split, zoom and close buttons in a pane header have a larger click area. A click near a button no longer focuses the pane by mistake.
- Mouse reports keep the correct format after a re-attach. Programs such as Textual no longer get every click at the top-left cell.

## v0.11.0 - 2026-10-22

Thurm now gives agents and scripts more control over panes. It also adds shell completions and fixes stray text in attached copies.

### New features

- Agents get the guide from the `thurm` they run, and `thurm skill setup` installs it for Claude Code, Codex, OpenCode and Pi. The CLI also gains layout commands for background panes, split sizes and cross-tab moves.
- Thurm now prints shell completion scripts for bash, elvish, fish, powershell and zsh with `thurm completion <shell>`. Your shell then completes `thurm` commands and options.
- Tab asks supported programs for their own completions, so they stay current. Bundled specs now cover sofka, vesnik, enklava, sefko, thurm, codex, mailerlite and mailersend.

### Fixes

- Attached copies no longer show stray text, such as `1m`, after you switch back to a window.
- Prompt marks in replayed zsh output now appear at the correct column.

### Other changes

- Thurm now uses a newer lock library. Locks that many threads share perform better under contention.
- To build Thurm from source, you now need Rust 1.95 or later.

## v0.10.1 - 2026-10-21

This release fixes a security advisory in a certificate library and restores the CI build.

### Fixes

- The v0.10.0 release built no artifacts because CI failed. This fix updates `rustls-webpki` to 0.103.16 (RUSTSEC-2026-0382) and makes CI pass.

## v0.10.0 - 2026-10-20

This release lets you run Thurm with a headscale coordination server. It also lets you pair a phone when HTTPS is off on your tailnet.

### New features

- Set `tailscale.control_url` to sign in to headscale or another coordination server. Set `tailscale.plain_listen` to pair a phone when HTTPS is off. The Pair iPhone sheet now checks the command-line tool and shows how to install it. A new Linux server guide and `install.sh` script install Thurm on Linux.
