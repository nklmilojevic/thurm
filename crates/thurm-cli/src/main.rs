//! `thurm` — control Thurm from the command line.
//!
//! Designed to be usable by coding agents: every command works on the current pane by default
//! (`$THURM_PANE_ID`), prints plain text, supports `--json`, and uses exit codes
//! (0 ok, 1 error, 124 wait timeout).

mod acp;
mod agent;
mod agent_prompt;
mod attach;
mod browser;
mod clip;
mod cp;
mod diff;
mod emit;
mod events;
mod ext;
mod hook_pgrp;
mod ios;
mod iroh;
mod layouts;
mod mcp;
mod migrate;
mod open;
mod pair;
mod remote;
mod replay;
mod share;
mod skill;
mod tailscale;
mod task;
mod todo;
mod wireguard;

use std::io::{IsTerminal, Read, Write};
use std::process::ExitCode;

use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use thurm_client::{Client, ClientError, ConnectOptions, find_daemon};
use thurm_config::hooks;
use thurm_proto::{
    CaptureOpts, CreatePane, ENV_PANE_ID, FloatPlace, PaneId, PaneInfo, PaneSize, Request,
    Response, ScrollCmd, SplitDir, UiCommand, WaitCondition, WaitOutcome,
};

#[derive(Parser)]
#[command(
    name = "thurm",
    version,
    about = "Control Thurm terminal panes (tabs, splits, agents, capture, wait)",
    after_help = "Exit status: 0 success, 1 error, 2 `wait`: the pane exited (without --exit), \
                  3 `daemon status`: not running, 4 `daemon status`: running but incompatible, \
                  124 `wait`: timed out."
)]
struct Cli {
    /// Machine readable JSON output.
    #[arg(long, global = true)]
    json: bool,
    /// Talk to this `[[remote]]` host's daemon, through the tunnel Thurm keeps open to it.
    #[arg(long, global = true, value_name = "NAME")]
    remote: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

/// `--remote` is in effect: pane ids are the remote daemon's, so `$THURM_PANE_ID` (a pane of
/// this machine) is not a default.
static REMOTE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// How long `thurm send` waits between the text and its Enter.
pub(crate) const SEND_ENTER_DELAY: std::time::Duration = std::time::Duration::from_millis(150);

pub(crate) fn remote_mode() -> bool {
    REMOTE.load(std::sync::atomic::Ordering::Relaxed)
}

#[derive(Subcommand)]
enum WorkspaceCmd {
    /// Rename the workspace a pane is in (default: this one). With `new-tab --window`, which
    /// prints the new pane's id: `thurm workspace rename --pane $(thurm new-tab --window) api`.
    Rename {
        #[arg(short, long)]
        pane: Option<PaneId>,
        #[arg(required = true)]
        name: Vec<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum CliRemoteMode {
    Thurmd,
    Direct,
}

impl From<CliRemoteMode> for thurm_config::RemoteMode {
    fn from(m: CliRemoteMode) -> Self {
        match m {
            CliRemoteMode::Thurmd => Self::Thurmd,
            CliRemoteMode::Direct => Self::Direct,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum CliDirectTransport {
    Mosh,
    #[value(name = "mosh_only", alias = "mosh-only")]
    MoshOnly,
    Ssh,
}

impl From<CliDirectTransport> for thurm_config::DirectTransport {
    fn from(t: CliDirectTransport) -> Self {
        match t {
            CliDirectTransport::Mosh => Self::Mosh,
            CliDirectTransport::MoshOnly => Self::MoshOnly,
            CliDirectTransport::Ssh => Self::Ssh,
        }
    }
}

#[derive(Subcommand)]
enum RemoteCmd {
    /// Add a host: checks the connection, offers to install Thurm there, writes `[[remote]]`.
    /// The address says how: user@host, a Host alias or ssh://user@host:port is ssh; a
    /// *.ts.net name or a wss:// or ws://ADDR:PORT address is the tailnet, with no ssh target
    /// (no install offer: give it one later with `thurm remote edit NAME --ssh`).
    /// Pass `--mode direct` for plain SSH/Mosh hosts without `thurmd`.
    Add {
        name: String,
        /// The host's address. Required unless `--iroh` is set. With `--tailnet` or `--iroh`,
        /// its ssh target, still used to install, check and hand off; its host is the peer's name
        /// when `--tailnet` has none. With `--mode direct`, user@host, host:port, [::1]:port,
        /// ssh://user@host:port, or an ssh Host alias.
        #[arg(value_name = "ADDRESS", required_unless_present = "iroh")]
        address: Option<String>,
        /// The daemon's socket there (default: what `thurm socket-path` prints there).
        #[arg(long)]
        socket: Option<String>,
        /// Reach the daemon over the tailnet as well as having ADDRESS as its ssh target (it
        /// serves there with `thurm tailscale on`): a peer's name, or its wss:// or
        /// ws://ADDR:PORT address. Through Thurm's own Tailscale node when it runs here, else
        /// this Mac's Tailscale.
        #[arg(long, num_args = 0..=1, default_missing_value = "", value_name = "PEER|URL")]
        tailnet: Option<String>,
        /// Reach the daemon peer-to-peer over Iroh QUIC using its 64-char hex EndpointId.
        #[arg(long, value_name = "ENDPOINT_ID", conflicts_with = "tailnet")]
        iroh: Option<String>,
        /// Optional custom `https://` Iroh relay URL (requires `--iroh`).
        #[arg(long, value_name = "URL", requires = "iroh")]
        iroh_relay: Option<String>,
        /// Sidebar icon for this host (e.g. mac-studio, mac-mini, macbook, server, or an SF Symbol).
        #[arg(long, value_name = "ICON")]
        icon: Option<String>,
        /// Route SSH connections to this host through a `[wireguard.<profile>]` tunnel.
        #[arg(long, value_name = "PROFILE", conflicts_with_all = ["tailnet", "iroh"])]
        wireguard: Option<String>,
        /// Connection mode: `thurmd` (remote daemon, default) or `direct` (pure-Rust SSH/Mosh).
        #[arg(long, value_enum, default_value_t = CliRemoteMode::Thurmd)]
        mode: CliRemoteMode,
        /// Transport for `--mode direct` (`mosh`, `mosh_only`, or `ssh`; default: `mosh`).
        #[arg(long, value_enum)]
        transport: Option<CliDirectTransport>,
        /// SSH username override for `--mode direct`.
        #[arg(long, value_name = "USER")]
        user: Option<String>,
        /// Private key path for `--mode direct`.
        #[arg(long, value_name = "PATH")]
        identity_file: Option<String>,
        /// Pinned server host key fingerprint (`SHA256:<base64>`) for `--mode direct` (repeatable).
        #[arg(long = "host-key", value_name = "SHA256:...")]
        host_keys: Vec<String>,
        /// Remote `mosh-server` binary path for `--mode direct`.
        #[arg(long, value_name = "PATH")]
        mosh_server: Option<String>,
        /// UDP port or `START:END` range for Mosh in `--mode direct`.
        #[arg(long, value_name = "PORT|START:END")]
        mosh_ports: Option<String>,
        /// Answer yes to every question (never auto-trusts unknown host keys in `--mode direct`).
        #[arg(long, short = 'y', conflicts_with = "no")]
        yes: bool,
        /// Answer no to every question.
        #[arg(long)]
        no: bool,
    },
    /// List hosts and their connection state.
    #[command(alias = "ls")]
    List,
    /// Forget a host (its daemon and panes keep running there).
    #[command(alias = "rm")]
    Remove { name: String },
    /// Change a host's ssh target, sidebar icon, WireGuard profile, or direct SSH/Mosh options.
    #[command(group(clap::ArgGroup::new("edit_fields").required(true).multiple(true)))]
    Edit {
        name: String,
        /// The ssh target: a Host alias, user@host, host:port, or ssh://user@host:port.
        #[arg(long, value_name = "TARGET", group = "edit_fields")]
        ssh: Option<String>,
        /// Sidebar icon (e.g. mac-studio, mac-mini, macbook, server, an SF Symbol, or "" for default).
        #[arg(long, value_name = "ICON", group = "edit_fields")]
        icon: Option<String>,
        /// Route SSH connections through a `[wireguard.<profile>]` tunnel.
        #[arg(
            long,
            value_name = "PROFILE",
            conflicts_with = "clear_wireguard",
            group = "edit_fields"
        )]
        wireguard: Option<String>,
        /// Detach the host's WireGuard tunnel profile.
        #[arg(long, conflicts_with = "wireguard", group = "edit_fields")]
        clear_wireguard: bool,
        /// Direct transport for `mode = "direct"` hosts (`mosh`, `mosh_only`, or `ssh`).
        #[arg(long, value_enum, group = "edit_fields")]
        transport: Option<CliDirectTransport>,
        /// SSH username override for `mode = "direct"` hosts ("" to clear).
        #[arg(long, value_name = "USER", group = "edit_fields")]
        user: Option<String>,
        /// Private key path for `mode = "direct"` hosts ("" to clear).
        #[arg(long, value_name = "PATH", group = "edit_fields")]
        identity_file: Option<String>,
        /// Pinned server host key fingerprints (`SHA256:<base64>`) for `mode = "direct"` hosts (replaces existing pins).
        #[arg(
            long = "host-key",
            value_name = "SHA256:...",
            conflicts_with = "clear_host_keys",
            group = "edit_fields"
        )]
        host_keys: Vec<String>,
        /// Clear pinned `host_keys` on a `mode = "direct"` host (falls back to `known_hosts`).
        #[arg(long, conflicts_with = "host_keys", group = "edit_fields")]
        clear_host_keys: bool,
        /// Remote `mosh-server` binary path for `mode = "direct"` hosts ("" to clear).
        #[arg(long, value_name = "PATH", group = "edit_fields")]
        mosh_server: Option<String>,
        /// UDP port or `START:END` range for `mode = "direct"` hosts ("" to clear).
        #[arg(long, value_name = "PORT|START:END", group = "edit_fields")]
        mosh_ports: Option<String>,
    },
    /// Connection state of one host (or all).
    Status {
        name: Option<String>,
        /// For `mode = "direct"` hosts: probe live SSH reachability and host key trust without
        /// needing `thurmd`.
        #[arg(long)]
        probe: bool,
    },
    /// Install this build of Thurm on a host, and upgrade its daemon in place.
    Install {
        name: String,
        /// Answer yes to every question (a daemon restart that stops programs still asks).
        #[arg(long, short = 'y', conflicts_with = "no")]
        yes: bool,
        /// Answer no to every question.
        #[arg(long)]
        no: bool,
    },
    /// Check what a host needs (Thurm, lingering, PATH, agents, sign-in, hooks), and fix it.
    Doctor {
        /// Default: every host.
        name: Option<String>,
        /// Offer the fix for every problem found.
        #[arg(long)]
        fix: bool,
        /// With --fix: run every fix without asking (fixes that need a terminal are listed;
        /// a daemon restart or an installer script still asks).
        #[arg(long, short = 'y', requires = "fix")]
        yes: bool,
    },
    /// The TCP ports programs in a host's panes listen on.
    Ports { name: String },
    /// The forwards the Thurm app has open (of one host, or all), with the connections each
    /// carries.
    Forwards { name: Option<String> },
    /// Open a host's port on this machine (127.0.0.1), or forward the configured local SSH agent
    /// socket to the host (`--ssh-agent`), until interrupted.
    Forward {
        name: String,
        /// The host's port, or a link to its localhost (`http://localhost:5173/app`).
        #[arg(
            value_name = "PORT|URL",
            required_unless_present = "ssh_agent",
            conflicts_with = "ssh_agent"
        )]
        target: Option<String>,
        /// The local port (default: the host's port number when free, else one remembered or
        /// free).
        #[arg(long, value_name = "PORT", conflicts_with = "ssh_agent")]
        local: Option<u16>,
        /// Print the URL without opening it in the browser.
        #[arg(long, conflicts_with = "ssh_agent")]
        no_open: bool,
        /// Forward the configured local SSH agent socket safely on demand until interrupted.
        #[arg(long)]
        ssh_agent: bool,
    },
    /// Discover peers on the tailnet and probe their Thurm daemons
    Discover {
        /// Show all netmap peers, including ones without a reachable Thurm daemon.
        #[arg(long)]
        all: bool,
        /// Also probe plain ws://...:7297 over the embedded tailnet node when available.
        #[arg(long)]
        include_plain: bool,
        /// Per-peer probe timeout in milliseconds (default 3000, clamped 500..=8000).
        #[arg(long, value_name = "MS")]
        timeout_ms: Option<u32>,
        /// Add discovered ready peers to config (specify HOST to add one peer, or omit to add all new ready peers).
        #[arg(long, num_args = 0..=1, default_missing_value = "", value_name = "HOST")]
        add: Option<String>,
        /// Answer yes to confirmation prompts when adding discovered peers.
        #[arg(long, conflicts_with = "no")]
        yes: bool,
        /// Answer no to confirmation prompts when adding discovered peers.
        #[arg(long)]
        no: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Dir {
    Right,
    Down,
    Left,
    Up,
}

impl From<Dir> for SplitDir {
    fn from(d: Dir) -> Self {
        match d {
            Dir::Right => SplitDir::Right,
            Dir::Down => SplitDir::Down,
            Dir::Left => SplitDir::Left,
            Dir::Up => SplitDir::Up,
        }
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Attach to a pane. Press Ctrl-] then d to detach.
    Attach {
        #[arg(short, long)]
        pane: PaneId,
    },
    /// Inspect or report agent state.
    Agent {
        #[command(subcommand)]
        action: agent::AgentCmd,
    },
    /// List panes.
    #[command(alias = "ls")]
    List,
    /// Print the id of the pane this command runs in.
    PaneId,
    /// Show details about a pane.
    Info {
        #[arg(short, long)]
        pane: Option<PaneId>,
    },
    /// Open a new tab running COMMAND (default: shell).
    NewTab {
        /// Pane whose workspace receives the tab (default: current pane).
        #[arg(short, long)]
        pane: Option<PaneId>,
        #[arg(long)]
        cwd: Option<String>,
        /// Open in a new workspace (in the background) instead of a tab.
        #[arg(long)]
        window: bool,
        /// Keep the pane open after the command exits.
        #[arg(long)]
        hold: bool,
        /// Leave the focus, the selected tab and the app where they are.
        #[arg(long)]
        background: bool,
        /// Tab title.
        #[arg(long)]
        title: Option<String>,
        /// Wait for COMMAND to exit, and exit with its status.
        #[arg(long)]
        wait: bool,
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
    },
    /// Split a pane and run COMMAND in the new half (default: shell).
    Split {
        #[arg(short, long, value_enum, default_value = "right")]
        dir: Dir,
        /// Pane to split (default: current pane).
        #[arg(short, long)]
        pane: Option<PaneId>,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        hold: bool,
        /// The new pane's share of the split, in percent (default: half).
        #[arg(long, value_name = "PERCENT", value_parser = clap::value_parser!(u8).range(1..=99))]
        size: Option<u8>,
        /// Leave the focus and the app where they are.
        #[arg(long)]
        background: bool,
        /// Wait for COMMAND to exit, and exit with its status.
        #[arg(long)]
        wait: bool,
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
    },
    /// Zoom a pane to fill its tab, or restore the splits (default: toggle).
    Zoom {
        #[arg(short, long)]
        pane: Option<PaneId>,
        #[arg(long, conflicts_with = "off")]
        on: bool,
        #[arg(long)]
        off: bool,
    },
    /// Gather the agents of this window's tabs into one grid tab, or put them back (default:
    /// toggle). Their programs keep running.
    Wall {
        /// A pane of the window (default: current pane).
        #[arg(short, long)]
        pane: Option<PaneId>,
        #[arg(long, conflicts_with = "off")]
        on: bool,
        #[arg(long)]
        off: bool,
    },
    /// Float a pane above its tab's splits, as a card you can move and resize, or dock it back
    /// (default: toggle). Its program keeps running.
    Float {
        /// Pane to float (default: current pane).
        #[arg(short, long)]
        pane: Option<PaneId>,
        #[arg(long, conflicts_with_all = ["off", "minimize", "restore"])]
        on: bool,
        #[arg(long, conflicts_with_all = ["frame", "cells"])]
        off: bool,
        /// Minimize it to a chip in its tab (floating it first if it is in the splits; with
        /// `--frame` or `--cells`, there), without focusing it. Its program keeps running.
        #[arg(long, conflicts_with_all = ["off", "restore"])]
        minimize: bool,
        /// Bring a minimized card back (with `--frame` or `--cells`, there), without focusing it.
        #[arg(long, conflicts_with = "off")]
        restore: bool,
        #[command(flatten)]
        place: PlaceArgs,
    },
    /// Dock a floating pane back into its tab's splits.
    Dock {
        /// Pane to dock (default: current pane).
        #[arg(short, long)]
        pane: Option<PaneId>,
    },
    /// Run COMMAND (default: shell) in a new pane floating above a tab's splits.
    NewFloat {
        /// A pane of the tab (default: current pane).
        #[arg(short, long)]
        pane: Option<PaneId>,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        hold: bool,
        /// Leave the focus and the app where they are.
        #[arg(long)]
        background: bool,
        /// Wait for COMMAND to exit, and exit with its status.
        #[arg(long)]
        wait: bool,
        /// Start it minimized to a chip in the tab, for a command to run out of the way: it
        /// takes neither the focus nor the screen (implies `--background`).
        #[arg(long)]
        minimized: bool,
        #[command(flatten)]
        place: PlaceArgs,
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
    },
    /// Move a pane next to another one, in its tab or another tab; its program keeps running.
    Move {
        /// Pane to move (default: current pane).
        #[arg(short, long)]
        pane: Option<PaneId>,
        /// The pane to put it next to.
        #[arg(long, value_name = "PANE")]
        to: PaneId,
        /// Which side of that pane.
        #[arg(short, long, value_enum, default_value = "right")]
        dir: Dir,
        /// Its share of the new split, in percent (default: half).
        #[arg(long, value_name = "PERCENT", value_parser = clap::value_parser!(u8).range(1..=99))]
        size: Option<u8>,
    },
    /// Swap the places of two panes, in one tab or across tabs.
    Swap {
        /// Default: current pane.
        #[arg(short, long)]
        pane: Option<PaneId>,
        #[arg(long, value_name = "PANE")]
        with: PaneId,
    },
    /// The pane with keyboard focus in the app (or the last one that had it).
    Focused {
        /// The panes that had focus, most recent first.
        #[arg(long)]
        history: bool,
    },
    /// Fork the agent session of a pane (Claude Code, Codex, Pi, OpenCode; needs hooks) into a
    /// new split or tab: `claude --resume <id> --fork-session`, `codex fork <id>`,
    /// `pi --fork <id>`, `opencode --session <id> --fork`.
    Fork {
        /// Pane running the agent (default: current pane).
        #[arg(short, long)]
        pane: Option<PaneId>,
        /// Split direction; a new tab when omitted.
        #[arg(short, long, value_enum)]
        split: Option<Dir>,
    },
    /// Completions for what is typed at a pane's prompt (what Tab offers in the app).
    Complete {
        #[arg(short, long)]
        pane: Option<PaneId>,
    },
    /// Print the shell completion script for `thurm` itself (e.g. `thurm completion fish | source`).
    Completion { shell: clap_complete::Shell },
    /// Processes running in panes and the TCP ports they listen on (dev servers, ...).
    Procs {
        #[arg(short, long)]
        pane: Option<PaneId>,
        /// Only processes with listening ports.
        #[arg(long)]
        ports: bool,
    },
    /// Launch a coding agent preset (see `thurm presets`) in a new tab or split.
    Launch {
        preset: String,
        #[arg(short, long, value_enum)]
        split: Option<Dir>,
        #[arg(long)]
        cwd: Option<String>,
    },
    /// List agent launch presets.
    Presets,
    /// Type text into a pane (Enter is appended unless --no-enter). Reads stdin with `-`.
    Send {
        #[arg(short, long)]
        pane: Option<PaneId>,
        #[arg(long)]
        no_enter: bool,
        /// Send as a bracketed paste (safe for multi-line text).
        #[arg(long)]
        paste: bool,
        text: Vec<String>,
    },
    /// Send keys: Enter, Tab, Escape, Up, Down, Left, Right, Backspace, C-c, C-d, M-x, ...
    SendKeys {
        #[arg(short, long)]
        pane: Option<PaneId>,
        keys: Vec<String>,
    },
    /// Print the screen (or scrollback) of a pane.
    Capture {
        #[arg(short, long)]
        pane: Option<PaneId>,
        /// Last N lines including scrollback.
        #[arg(short = 'n', long)]
        lines: Option<u32>,
        /// Whole scrollback.
        #[arg(short = 'S', long)]
        scrollback: bool,
        /// Keep colors (ANSI escapes).
        #[arg(short = 'e', long)]
        ansi: bool,
    },
    /// Explain what happened in the pane's last finished command, with the on-device model
    /// (needs `ai.enabled = true`).
    Explain {
        #[arg(short, long)]
        pane: Option<PaneId>,
    },
    /// Wait for a condition. Exit code 124 on timeout.
    Wait {
        #[arg(short, long)]
        pane: Option<PaneId>,
        /// No output for this many milliseconds.
        #[arg(long, value_name = "MS")]
        idle: Option<u64>,
        /// The shell is back at a prompt (needs shell integration).
        #[arg(long)]
        prompt: bool,
        /// The pane's process exited.
        #[arg(long)]
        exit: bool,
        /// A regex matches the visible screen.
        #[arg(long, value_name = "REGEX")]
        r#match: Option<String>,
        /// The agent in the pane stopped working (idle or waiting for input).
        #[arg(long, alias = "until-free")]
        agent_free: bool,
        /// The agent finished its turn (needs `thurm hooks install`).
        #[arg(long)]
        agent_done: bool,
        /// The agent is waiting for input (permission prompt, question).
        #[arg(long)]
        agent_waiting: bool,
        /// Give up after this many seconds.
        #[arg(short, long, value_name = "SECS")]
        timeout: Option<f64>,
    },
    /// List panes running coding agents and their status.
    Agents,
    /// Focus a pane in the GUI.
    Focus { pane: PaneId },
    /// Equalize the splits of a pane's tab (Equalize Splits in the View menu).
    Equalize {
        #[arg(short, long)]
        pane: Option<PaneId>,
    },
    /// Close (kill) one or more panes.
    Close {
        /// Pane ID(s) to close (defaults to $THURM_PANE_ID).
        #[arg(value_name = "PANE")]
        panes: Vec<PaneId>,
        /// Target pane ID(s) (useful with `--undoable`).
        #[arg(short, long = "pane", value_name = "PANE")]
        pane_flag: Vec<PaneId>,
        /// Keep pane(s) quarantined for SECS seconds (1-600, default 120) for `thurm undo-close`.
        /// Pass an explicit duration as `--undoable=SECS` so positional pane IDs are never misparsed.
        #[arg(
            long,
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "120",
            value_name = "SECS"
        )]
        undoable: Option<u32>,
    },
    /// Restore the most recently undoably closed pane or pane group.
    UndoClose,
    /// Set the tab title of a pane (empty to reset).
    Title {
        #[arg(short, long)]
        pane: Option<PaneId>,
        title: Vec<String>,
    },
    /// Run a Lua script in the daemon, with the `thurm` API of plugins (`-` reads it from
    /// stdin). What it logs is printed, then what it returns.
    Do {
        /// With --remote: also send the .lua files beside FILE (a few levels deep) for
        /// `require`. Only what you are fine sending to that host.
        #[arg(long)]
        with_modules: bool,
        file: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Plugins: list, make, install, enable and disable them, read their logs.
    Plugin {
        #[command(subcommand)]
        action: ext::PluginCmd,
    },
    /// Actions: your `[[commands]]`, and what plugins and the app provide.
    Action {
        #[command(subcommand)]
        action: ext::ActionCmd,
    },
    /// Live interactive todo checklist for a pane or shared named list.
    Todo(todo::TodoArgs),
    /// Show scoped git diff for a pane's repository.
    Diff(diff::DiffArgs),
    /// Show recent git commits for a pane's repository.
    Commits(diff::CommitsArgs),
    /// The app's workspaces.
    Workspace {
        #[command(subcommand)]
        action: WorkspaceCmd,
    },
    /// Scroll a pane's viewport.
    Scroll {
        #[arg(short, long)]
        pane: Option<PaneId>,
        #[arg(value_parser = ["up", "down", "top", "bottom", "prev-prompt", "next-prompt"])]
        to: String,
    },
    /// Clear a pane's scrollback.
    Clear {
        #[arg(short, long)]
        pane: Option<PaneId>,
    },
    /// Show a desktop notification from this pane (OSC 777).
    Notify { title: String, body: Vec<String> },
    /// Print the saved window/tab/split layout as JSON.
    Layout {
        #[command(subcommand)]
        action: Option<layouts::LayoutCmd>,
    },
    /// Show Program Resume Protocol (OSC 7577) records held for panes and their trust status.
    Resume {
        /// Pane to inspect (defaults to the local `$THURM_PANE_ID`, except with `--remote`;
        /// otherwise lists all panes).
        #[arg(short, long)]
        pane: Option<PaneId>,
        /// Show records for every pane.
        #[arg(short, long, conflicts_with = "pane")]
        all: bool,
    },
    /// Stream state changes as JSON Lines.
    Events {
        #[arg(long)]
        pane: Option<PaneId>,
        /// Only these event types, comma-separated: `--filter PaneClosed,LayoutChanged`.
        #[arg(long, value_delimiter = ',', ignore_case = true)]
        filter: Vec<events::Kind>,
    },
    /// Reload ~/.config/thurm/config.toml.
    Reload,
    /// Change a setting in config.toml and reload: `thurm set window.tab_style sidebar`.
    /// Strings may be given bare; other values are TOML (`true`, `240.0`).
    Set { key: String, value: String },
    /// List themes, or set one: `thurm theme nord`, `thurm theme light:catppuccin-latte,dark:catppuccin-mocha`.
    Theme { spec: Option<String> },
    /// Write a session snapshot now.
    Save,
    /// Daemon control.
    Daemon {
        /// install-launchd / uninstall-launchd (macOS), install-systemd / uninstall-systemd
        /// (Linux): start the daemon at login, so sessions are there before the app is opened.
        /// upgrade: replace a daemon left running by an older Thurm with this one's, keeping
        /// every pane running.
        #[arg(value_parser = ["status", "start", "stop", "upgrade", "install-launchd", "uninstall-launchd", "install-systemd", "uninstall-systemd"])]
        action: String,
    },
    /// Serve this daemon over Tailscale: its own device on your tailnet, reached by your phone
    /// and other devices without ssh.
    Tailscale {
        #[command(subcommand)]
        action: tailscale::TailscaleCmd,
    },
    /// Serve this daemon peer-to-peer over Iroh QUIC and manage authorized peers.
    Iroh {
        #[command(subcommand)]
        action: iroh::IrohCmd,
    },
    /// Pair an iPhone or iPad with this host: scan the QR code with the Thurm app, then allow the
    /// phone here. The phone gets every route this host has: Tailscale, Iroh and SSH.
    Pair {
        /// The name the phone shows (default: the daemon's name on the tailnet, else this
        /// machine's name).
        #[arg(long)]
        name: Option<String>,
        /// The address the phone reaches this machine's SSH server at (default: this machine's
        /// address on its default network, port 22).
        #[arg(long, value_name = "HOST[:PORT]")]
        address: Option<String>,
        /// Print only the link, no QR code. The phone is then added by hand.
        #[arg(long)]
        link: bool,
    },
    /// Show who the daemon sees on this connection.
    Whoami,
    /// Print the config file path.
    ConfigPath,
    /// Print the daemon socket path (what `thurmd` and `thurm` use by default).
    SocketPath,
    /// What this `thurm` is (build, protocol, socket) as JSON; read by the app over ssh.
    #[command(hide = true)]
    RemoteInfo,
    /// Remote workspaces: thurmd on other machines, reached with ssh or over the tailnet.
    Remote {
        #[command(subcommand)]
        action: RemoteCmd,
    },
    /// Userspace WireGuard tunnel profiles (`[wireguard.<name>]`): list, inspect, import, remove.
    #[command(alias = "wg")]
    Wireguard {
        #[command(subcommand)]
        action: wireguard::WireguardCmd,
    },
    /// Manage local and remote agent task worktrees, parallel compare arenas, and cross-agent handoff.
    Task {
        #[command(subcommand)]
        action: task::TaskCmd,
    },
    /// Hand the repository here to an agent on a remote host: pushes a snapshot (uncommitted
    /// changes included) to a worktree there and opens a tab running PRESET in it. Committed
    /// results come back as refs/remotes/thurm-<host>/agent/<name>. Needs --remote.
    Handoff {
        /// Agent preset to start (see `thurm --remote NAME presets`); a shell when omitted.
        #[arg(long)]
        preset: Option<String>,
        /// Branch to create: agent/<name> (default: a generated name).
        #[arg(long)]
        branch: Option<String>,
        /// Repository (default: the current directory).
        #[arg(long)]
        path: Option<std::path::PathBuf>,
        /// List handoffs.
        #[arg(long, conflicts_with_all = ["fetch", "cleanup"])]
        list: bool,
        /// Fetch a handoff's committed work now.
        #[arg(long, value_name = "ID", conflicts_with = "cleanup")]
        fetch: Option<String>,
        /// Remove a handoff's worktree on its host (after a final fetch).
        #[arg(long, value_name = "ID")]
        cleanup: Option<String>,
        /// With --cleanup: remove even with uncommitted or unfetched work.
        #[arg(long, requires = "cleanup")]
        force: bool,
    },
    /// Install, remove or check the agent hooks that report status to Thurm
    /// (Claude Code, Codex, Pi, Antigravity, OpenCode).
    Hooks {
        #[arg(value_parser = ["install", "uninstall", "status"])]
        action: String,
        /// Only this agent (claude, codex, pi, agy, opencode). Default: every agent whose config
        /// directory exists.
        #[arg(long)]
        agent: Option<String>,
    },
    /// The skill that teaches coding agents (Claude Code, Codex, OpenCode, Pi, Antigravity) to
    /// drive Thurm: print its guide, or install it.
    Skill {
        #[command(subcommand)]
        action: skill::SkillCmd,
    },
    /// Called by agent hooks: report an agent event for this pane. Reads the hook's JSON on
    /// stdin. Silent, and always succeeds, so it can never break the agent.
    #[command(hide = true)]
    AgentHook {
        agent: Option<String>,
        event: Option<String>,
    },
    /// Copy to and paste from the clipboard of the Thurm app showing this pane (also on a
    /// remote host). Run as pbcopy, pbpaste, xclip, xsel, wl-copy or wl-paste, thurm acts as
    /// that tool (see `thurm remote doctor`).
    Clip {
        #[command(subcommand)]
        action: clip::ClipCmd,
    },
    /// Open a URL or file in the Thurm app showing this pane (also on a remote host, with
    /// automatic `localhost` port forwarding). Run as `thurm-open`, thurm acts as a single-word
    /// opener suitable for `$BROWSER=thurm-open`. Run as `zed`, thurm opens paths in local Zed.
    Open {
        /// Pane to associate with the open (default: current `$THURM_PANE_ID`, except with `--remote`).
        #[arg(short, long)]
        pane: Option<PaneId>,
        /// Prefer Leaf when available on the pane's host.
        #[arg(long)]
        leaf: bool,
        /// Open host file/directory paths in a local application on the attached Thurm app (e.g. `zed`).
        #[arg(long)]
        app: Option<String>,
        /// Print extra diagnostics (such as a detected OAuth localhost callback port) to stderr.
        #[arg(short, long)]
        verbose: bool,
        /// URLs or file paths to open.
        #[arg(required = true)]
        targets: Vec<String>,
    },
    /// Copy files between this machine and a remote host: a host's file is NAME:PATH (`~` and
    /// relative paths are under the home directory there). Several files go into a folder.
    Cp {
        /// Replace a file that is already at the destination.
        #[arg(long, short = 'f')]
        force: bool,
        /// The files to copy, then where to: `notes.txt devbox:work/`, `devbox:app.log .`
        #[arg(required = true, num_args = 2.., value_name = "SOURCE... DEST")]
        paths: Vec<String>,
    },
    /// Open and control native WKWebView browser preview surfaces (`open`, `screenshot`, `console`, `network`, `eval`, `click`, `wait`).
    Browser(browser::BrowserArgs),
    /// Migrate settings, colors, fonts, and keybindings from Ghostty, Alacritty, Kitty,
    /// tmux, WezTerm, iTerm2, or Zellij into Thurm's config.toml.
    Migrate(migrate::MigrateArgs),
    /// Run a workspace-scoped Model Context Protocol (MCP) server over stdio or loopback HTTP.
    Mcp(mcp::McpArgs),
    /// Export a pane's bounded, secret-redacted session replay in asciicast v2 (`.cast`) format.
    Replay {
        #[command(subcommand)]
        action: replay::ReplayCmd,
    },
    /// Create, list, revoke, or approve ephemeral pane/workspace share links.
    Share(share::ShareArgs),
    /// Build iOS apps and install them on your phone from anywhere, through Thurm.
    Ios {
        #[command(subcommand)]
        action: ios::IosCmd,
    },
    /// Emit a fire-and-forget rich flow output card (`ESC _ thurm;flow;<json> ESC \`) to stdout.
    Emit(emit::EmitArgs),
    /// Start an ACP agent chat session (or translate typed CLI flags via `--typed`).
    Acp(acp::AcpArgs),
    /// Run a coding agent CLI directly with `THURM_PLAIN=1`, bypassing shell ACP wrappers.
    Plain(acp::PlainArgs),
}

fn main() -> ExitCode {
    let mut args = std::env::args_os();
    if let Some(argv0) = args.next() {
        let rest: Vec<std::ffi::OsString> = args.collect();
        if let Some(code) = open::run_as_tool(&argv0, &rest) {
            return code;
        }
        if let Some(code) = clip::run_as_tool(&argv0, rest) {
            return code;
        }
    }
    // Thurm's own Tab completion asks `THURM_COMPLETE=fish thurm -- thurm <words>` (see
    // completions/thurm.json); answers and exits when that is set.
    clap_complete::CompleteEnv::with_factory(Cli::command)
        .var("THURM_COMPLETE")
        .complete();
    let cli = match parse_cli_from(std::env::args_os()) {
        Ok(cli) => cli,
        Err(e) => e.exit(),
    };
    match run(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("thurm: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Parse CLI argv, isolating raw trailing arguments after `plain PROGRAM` before Clap
/// inspects them so a first native flag containing non-UTF-8 bytes passes through unchanged.
pub(crate) fn parse_cli_from<I, T>(args: I) -> Result<Cli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString>,
{
    let raw: Vec<std::ffi::OsString> = args.into_iter().map(Into::into).collect();
    if let Some((prefix, tail)) = acp::split_plain_argv(&raw) {
        let mut cli = Cli::try_parse_from(prefix)?;
        if let Cmd::Plain(ref mut plain) = cli.cmd {
            plain.args = tail;
        }
        return Ok(cli);
    }
    Cli::try_parse_from(raw)
}

pub(crate) fn connect(spawn: bool) -> Result<std::sync::Arc<Client>, ClientError> {
    let daemon = if spawn { find_daemon() } else { None };
    Client::connect_with(
        ConnectOptions {
            spawn_daemon: daemon.as_deref(),
            client_name: "thurm-cli",
            ..Default::default()
        },
        &[
            thurm_proto::CAP_PLUGIN_BLOCK_LAYOUT,
            thurm_proto::CAP_OPAQUE_LAYOUT_NODES,
        ],
        |_| {},
        || {},
    )
}

struct PreparedAgentHook {
    session_output: Option<String>,
    request: Option<Request>,
    supports_decision: bool,
    cwd: Option<String>,
}

fn prepare_agent_hook(
    pane: PaneId,
    agent: String,
    raw_event: String,
    payload: &serde_json::Value,
    session_titles: impl FnOnce() -> bool,
    cli_off_path: impl FnOnce() -> Option<std::path::PathBuf>,
    home_override: Option<&std::path::Path>,
) -> PreparedAgentHook {
    let field = |k: &str| {
        payload
            .get(k)
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
    };
    let def = hooks::AGENTS.iter().find(|a| a.kind == agent);
    let event = def.map_or_else(
        || raw_event.to_ascii_lowercase(),
        |a| a.hook_event(&raw_event, payload),
    );
    let session_id = field("session_id")
        .or_else(|| field("conversationId"))
        .or_else(|| field("conversation_id"))
        .or_else(|| field("sessionID"));
    let is_claude_permission_request = agent == "claude"
        && event == "permission-prompt"
        && hooks::is_claude_permission_request(payload);
    // Exact absolute tool working directory reported by Claude Code's hook payload (never trimmed
    // so directory names with leading/trailing spaces are never rewritten to another directory).
    let cwd = is_claude_permission_request
        .then(|| {
            payload
                .get("cwd")
                .and_then(|v| v.as_str())
                .filter(|s| {
                    !s.is_empty()
                        && !s.chars().any(char::is_control)
                        && std::path::Path::new(s).is_absolute()
                })
                .map(str::to_owned)
        })
        .flatten();
    // The prompt, on prompt-submit: it names the session when the agent doesn't.
    // On Claude Code's synchronous PermissionRequest hook, build the verbatim `<Tool>: <Detail>`
    // string (or a non-verbatim tool-name fallback if formatting fails closed).
    let message = if is_claude_permission_request {
        hooks::format_claude_permission_request(payload)
            .or_else(|| hooks::claude_permission_fallback_message(payload))
    } else {
        field("message")
            .or_else(|| field("prompt"))
            .or_else(|| field("lastUserInput"))
            .or_else(|| field("last_user_input"))
    };
    let transcript_path = field("transcript_path").or_else(|| field("transcriptPath"));
    let suppress = agent == "agy"
        && event != "session-title"
        && match home_override {
            Some(home) => hooks::is_agy_subagent_with_home(
                Some(payload),
                &event,
                session_id.as_deref(),
                message.as_deref(),
                transcript_path.as_deref(),
                Some(home),
            ),
            None => hooks::is_agy_subagent(
                Some(payload),
                &event,
                session_id.as_deref(),
                message.as_deref(),
                transcript_path.as_deref(),
            ),
        };
    let session_output = (event == "session-start").then(|| {
        let name_session = !suppress && session_titles() && def.is_none_or(|a| !a.native_titles);
        let auto_todo = !suppress;
        let off_path = cli_off_path();
        let context = skill::session_context(pane, off_path.as_deref(), name_session, auto_todo);
        match def {
            Some(a) => a.session_output(&context),
            None => context,
        }
    });
    let request = (!suppress).then_some(Request::AgentHook {
        pane,
        agent,
        event,
        session_id,
        message,
        transcript_path,
        pgrp: None,
    });
    PreparedAgentHook {
        session_output,
        request,
        supports_decision: is_claude_permission_request && !suppress,
        cwd,
    }
}

fn finalize_agent_hook_request(
    req: Request,
    supports_decision: bool,
    has_hook_decision_cap: bool,
    agent_pgrp: Option<u32>,
    hook_cwd: Option<String>,
) -> Option<Request> {
    if supports_decision && !has_hook_decision_cap {
        // Legacy daemons without CAP_HOOK_DECISION answer policy rules via PTY keystrokes, which
        // would race Claude Code before its permission dialog mounts. Skip the synchronous hook
        // and let Claude Code's delayed Notification(permission_prompt) handle legacy daemons.
        return None;
    }
    Some(match req {
        Request::AgentHook {
            pane,
            agent,
            event,
            session_id,
            message,
            transcript_path,
            ..
        } if supports_decision => Request::AgentHookWithDecision {
            pane,
            agent,
            event,
            session_id,
            message,
            transcript_path,
            pgrp: agent_pgrp,
            cwd: hook_cwd,
        },
        Request::AgentHook {
            pane,
            agent,
            event,
            session_id,
            message,
            transcript_path,
            ..
        } => Request::AgentHook {
            pane,
            agent,
            event,
            session_id,
            message,
            transcript_path,
            pgrp: agent_pgrp,
        },
        other => other,
    })
}

fn format_hook_decision_stdout(resp: &Response) -> Option<String> {
    match resp {
        Response::HookDecision(thurm_proto::HookDecision::Allow) => {
            Some(hooks::claude_permission_decision_output(true, None))
        }
        Response::HookDecision(thurm_proto::HookDecision::Deny { message }) => Some(
            hooks::claude_permission_decision_output(false, message.as_deref()),
        ),
        _ => None,
    }
}

fn agent_hook(agent: Option<String>, event: Option<String>) {
    let (Some(agent), Some(event)) = (agent, event) else {
        return;
    };
    let Some(pane) = std::env::var(ENV_PANE_ID).ok().and_then(|v| v.parse().ok()) else {
        return;
    };
    let mut input = String::new();
    if !std::io::stdin().is_terminal() {
        let _ = std::io::stdin().take(1 << 20).read_to_string(&mut input);
    }
    let payload: serde_json::Value = serde_json::from_str(&input).unwrap_or_default();
    let prepared = prepare_agent_hook(
        pane,
        agent,
        event,
        &payload,
        || thurm_config::Config::load().map_or(true, |c| c.agents.session_titles),
        skill::cli_off_path,
        None,
    );
    if let Some(output) = prepared.session_output {
        // The agent adds a SessionStart hook's output to the session's context.
        print!("{output}");
        let _ = std::io::stdout().flush();
    }
    let Some(req) = prepared.request else {
        return;
    };
    let Ok(c) = connect(false) else { return };
    let pgrp = match &req {
        Request::AgentHook { agent, .. } | Request::AgentHookWithDecision { agent, .. } => {
            let daemon_pid = match &*c.hello.lock() {
                Some(Response::Hello { daemon_pid, .. }) => Some(*daemon_pid),
                _ => None,
            };
            Some(hook_pgrp::agent_pgrp(agent, daemon_pid))
        }
        _ => None,
    };
    let Some(req) = finalize_agent_hook_request(
        req,
        prepared.supports_decision,
        c.has_capability(thurm_proto::CAP_HOOK_DECISION),
        pgrp,
        prepared.cwd,
    ) else {
        return;
    };
    if let Ok(resp) = c.request(req)
        && let Some(output) = format_hook_decision_stdout(&resp)
    {
        println!("{output}");
        let _ = std::io::stdout().flush();
    }
}

fn hooks_cmd(action: &str, only: Option<&str>, json: bool) -> R {
    let agents: Vec<&hooks::HookAgent> = match only {
        Some(k) => hooks::AGENTS.iter().filter(|a| a.kind == k).collect(),
        None => hooks::AGENTS.iter().collect(),
    };
    if agents.is_empty() {
        let known = hooks::AGENTS
            .iter()
            .map(|a| a.kind)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!("unknown agent {:?} ({known})", only.unwrap_or("")).into());
    }
    let mut ok = true;
    let mut report = Vec::new();
    let mut seen = 0;
    for agent in agents {
        let path = agent.settings_path();
        let present = agent.is_present();
        // Without --agent, skip agents that aren't installed (no config directory).
        if only.is_none() && !present && !(json && action == "status") {
            continue;
        }
        seen += 1;
        let current = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("{}: {e}", path.display()).into()),
        };
        let total = agent.events.len();
        if action == "status" {
            let n = hooks::installed(agent, &current);
            if json {
                report.push(serde_json::json!({
                    "agent": agent.kind, "name": agent.name, "installed": n, "total": total,
                    "present": present, "path": path.display().to_string(),
                }));
                continue;
            }
            println!(
                "{}: {n}/{total} hooks installed ({})",
                agent.name,
                path.display()
            );
            ok &= n == total;
            continue;
        }
        let install = action == "install";
        if hooks::write_at(agent, &path, install)? == hooks::Written::Unchanged {
            println!("{}: nothing to change ({})", agent.name, path.display());
            continue;
        }
        println!(
            "{}: hooks {} ({}). Restart running sessions to pick them up.",
            agent.name,
            if install { "installed" } else { "removed" },
            path.display()
        );
    }
    if seen == 0 {
        // Nothing was said otherwise: an agent that never ran has no config directory yet.
        eprintln!(
            "thurm: no agent found (no ~/.claude, ~/.codex, ~/.pi, ~/.gemini/antigravity-cli or ~/.config/opencode); run the agent once, or pass --agent claude"
        );
        return Ok(ExitCode::FAILURE);
    }
    if json && action == "status" {
        println!("{}", serde_json::Value::Array(report));
        return Ok(ExitCode::SUCCESS);
    }
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Where `new-float` and `float` put a floating pane (default: where new floating panes go).
#[derive(clap::Args, Debug, Default)]
struct PlaceArgs {
    /// Its card as fractions of the tab's area, from the top left: `0.1,0.1,0.5,0.4`.
    #[arg(long, value_name = "X,Y,W,H", value_parser = parse_frame, conflicts_with = "cells")]
    frame: Option<[f64; 4]>,
    /// Its terminal COLSxROWS cells (at least 2 columns), its first cell COL, ROW cells from the
    /// anchor's first cell (may be negative): `2,1,40x10`. It keeps that size when the window
    /// is resized.
    #[arg(long, value_name = "COL,ROW,COLSxROWS", value_parser = parse_cells)]
    cells: Option<(i32, i32, u16, u16)>,
    /// The pane `--cells` counts from, in the same tab (default: the current pane); without
    /// `--pane`, the card goes on its tab. A card can't count from itself: placing the current
    /// pane needs another pane here.
    #[arg(long, value_name = "PANE", requires = "cells")]
    anchor: Option<PaneId>,
}

impl PlaceArgs {
    /// The place asked for, with the anchor defaulting to `anchor`.
    fn place(
        &self,
        anchor: impl FnOnce() -> Result<PaneId, String>,
    ) -> Result<Option<FloatPlace>, String> {
        if let Some(frame) = self.frame {
            return Ok(Some(FloatPlace::Fraction(frame)));
        }
        let Some((col, row, cols, rows)) = self.cells else {
            return Ok(None);
        };
        let anchor = match self.anchor {
            Some(a) => a,
            None => anchor()?,
        };
        Ok(Some(FloatPlace::Cells {
            anchor,
            col,
            row,
            cols,
            rows,
        }))
    }
}

fn parse_frame(s: &str) -> Result<[f64; 4], String> {
    let v: Vec<f64> = s
        .split(',')
        .map(|n| {
            n.trim()
                .parse::<f64>()
                .map_err(|_| format!("not a number: {n}"))
        })
        .collect::<Result<_, _>>()?;
    let [x, y, w, h] = v[..] else {
        return Err("expected X,Y,W,H".into());
    };
    if [x, y, w, h].iter().any(|f| !(0.0..=1.0).contains(f)) || w == 0.0 || h == 0.0 {
        return Err("fractions go from 0 to 1, and the width and height can't be 0".into());
    }
    Ok([x, y, w, h])
}

fn parse_cells(s: &str) -> Result<(i32, i32, u16, u16), String> {
    let bad = || "expected COL,ROW,COLSxROWS, e.g. 2,1,40x10".to_string();
    let mut parts = s.split(',');
    let (Some(col), Some(row), Some(size), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(bad());
    };
    let (cols, rows) = size.split_once(['x', 'X']).ok_or_else(bad)?;
    let col = col.trim().parse().map_err(|_| bad())?;
    let row = row.trim().parse().map_err(|_| bad())?;
    let cols: u16 = cols.trim().parse().map_err(|_| bad())?;
    let rows: u16 = rows.trim().parse().map_err(|_| bad())?;
    if cols < 2 || rows == 0 {
        return Err("the size is at least 2 columns by 1 row".into());
    }
    Ok((col, row, cols, rows))
}

/// Where `float` puts `pane`: with `--cells`, counting from another pane than the card itself
/// (default: `current`), since the app can't place a card by its own cells.
fn float_place(
    args: &PlaceArgs,
    pane: PaneId,
    current: Option<PaneId>,
) -> Result<Option<FloatPlace>, String> {
    const SELF: &str =
        "a card can't count from its own cells: pass another pane of the tab with --anchor";
    let place = args.place(|| current.ok_or_else(|| SELF.to_string()))?;
    if place.as_ref().and_then(FloatPlace::anchor) == Some(pane) {
        return Err(SELF.into());
    }
    Ok(place)
}

/// Refuses a `--cells` anchor that doesn't exist, or isn't in the tab of `pane` (when given),
/// before anything changes: the app would have nowhere to count from.
fn check_anchor(
    c: &Client,
    place: Option<&FloatPlace>,
    pane: Option<PaneId>,
) -> Result<(), String> {
    let Some(anchor) = place.and_then(FloatPlace::anchor) else {
        return Ok(());
    };
    if pane_info(c, anchor).is_none() {
        return Err(format!("no pane {anchor}"));
    }
    let Some(pane) = pane.filter(|&p| p != anchor) else {
        return Ok(());
    };
    let layout = match c.request(Request::GetLayout) {
        Ok(Response::Layout(Some(json))) => serde_json::from_str::<thurm_proto::Layout>(&json).ok(),
        _ => None,
    };
    same_tab(layout.as_ref(), pane, anchor)
}

/// `anchor` and `pane` are in one tab of `layout`. Anything short of that is refused: the app
/// puts a card placed in cells on its anchor's tab, wherever `pane` is.
fn same_tab(
    layout: Option<&thurm_proto::Layout>,
    pane: PaneId,
    anchor: PaneId,
) -> Result<(), String> {
    match layout.map(|l| (l.tab_of(pane), l.tab_of(anchor))) {
        Some((Some(a), Some(b))) if std::ptr::eq(a, b) => Ok(()),
        Some((Some(_), Some(_))) => Err(format!(
            "pane {anchor} (--anchor) is not in the tab of pane {pane}"
        )),
        // No layout from the app yet, an unreadable one, or one saved before a pane opened (it
        // saves half a second after a change).
        _ => Err(format!(
            "can't tell yet whether pane {anchor} (--anchor) is in the tab of pane {pane}: try \
             again, or leave out --pane (the card goes on the anchor's tab)"
        )),
    }
}

pub(crate) fn current_pane(p: Option<PaneId>) -> Result<PaneId, String> {
    if let Some(p) = p {
        return Ok(p);
    }
    if remote_mode() {
        return Err(
            "with --remote, name the remote pane with --pane (see `thurm --remote NAME list`)"
                .into(),
        );
    }
    std::env::var(ENV_PANE_ID)
        .ok()
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| format!("not running inside Thurm (no ${ENV_PANE_ID}); pass --pane"))
}

type R = Result<ExitCode, Box<dyn std::error::Error>>;

fn run(cli: Cli) -> R {
    let json = cli.json;
    let remote = cli.remote.clone();
    if remote.is_some() {
        if matches!(
            cli.cmd,
            Cmd::PaneId
                | Cmd::ConfigPath
                | Cmd::SocketPath
                | Cmd::Completion { .. }
                | Cmd::RemoteInfo
                | Cmd::Notify { .. }
                | Cmd::Daemon { .. }
                | Cmd::AgentHook { .. }
                | Cmd::Hooks { .. }
                | Cmd::Skill { .. }
                | Cmd::Remote { .. }
                | Cmd::Wireguard { .. }
                | Cmd::Cp { .. }
                | Cmd::Pair { .. }
                | Cmd::Ios { .. }
                | Cmd::Theme { .. }
                | Cmd::Set { .. }
                | Cmd::Reload
                | Cmd::Migrate(_)
                | Cmd::Emit(_)
                | Cmd::Acp(_)
                | Cmd::Plain(_)
        ) {
            return Err(
                "--remote works with commands that talk to a daemon's panes \
                        (agents, list, capture, send, wait, launch, ...) and handoff"
                    .into(),
            );
        }
        if matches!(
            cli.cmd,
            Cmd::Tailscale {
                action: tailscale::TailscaleCmd::Peers | tailscale::TailscaleCmd::Nc { .. }
            }
        ) {
            return Err(
                "tailscale peers and nc dial through this machine's Tailscale device; \
                        drop --remote"
                    .into(),
            );
        }
        if matches!(cli.cmd, Cmd::Iroh { .. }) {
            return Err(
                "iroh commands manage this machine's local daemon and config; drop --remote".into(),
            );
        }
        REMOTE.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    match cli.cmd {
        Cmd::Events { pane, filter } => events::run(remote.as_deref(), pane, &filter),
        Cmd::Emit(args) => emit::run(args),
        // Through the dial socket, not the daemon's protocol.
        Cmd::Tailscale {
            action: tailscale::TailscaleCmd::Peers,
        } => tailscale::peers(json),
        Cmd::Tailscale {
            action: tailscale::TailscaleCmd::Nc { host, port },
        } => tailscale::nc(&host, port),
        Cmd::Iroh {
            action:
                action @ (iroh::IrohCmd::Id { client: true }
                | iroh::IrohCmd::Enable { .. }
                | iroh::IrohCmd::Disable
                | iroh::IrohCmd::RelayCheck { .. }),
        } => iroh::run_local(action, json),
        Cmd::Attach { pane } => attach::run(pane, remote.as_deref(), json),
        Cmd::Clip { action } => clip::run(action, remote.is_some()),
        Cmd::Acp(args) => acp::run_acp(args, json),
        Cmd::Plain(args) => acp::run_plain(args),
        Cmd::Cp { force, paths } => cp::run(&paths, force, json),
        Cmd::SocketPath => {
            println!("{}", thurm_config::socket_path().display());
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Completion { shell } => {
            clap_complete::generate(shell, &mut Cli::command(), "thurm", &mut std::io::stdout());
            Ok(ExitCode::SUCCESS)
        }
        Cmd::RemoteInfo => remote::remote_info(),
        Cmd::Wireguard { action } => wireguard::run(action, json),
        Cmd::Remote { action } => match action {
            RemoteCmd::Add {
                name,
                address,
                socket,
                tailnet,
                iroh,
                iroh_relay,
                icon,
                wireguard,
                mode,
                transport,
                user,
                identity_file,
                host_keys,
                mosh_server,
                mosh_ports,
                yes,
                no,
            } => remote::add(remote::AddOptions {
                name,
                address: address.unwrap_or_default(),
                socket,
                tailnet,
                iroh,
                iroh_relay,
                icon,
                wireguard,
                mode: mode.into(),
                transport: transport.map(Into::into),
                user,
                identity_file,
                host_keys,
                mosh_server,
                mosh_ports,
                assume: if yes {
                    Some(true)
                } else if no {
                    Some(false)
                } else {
                    None
                },
            }),
            RemoteCmd::List => remote::list(json),
            RemoteCmd::Remove { name } => remote::remove(&name),
            RemoteCmd::Edit {
                name,
                ssh,
                icon,
                wireguard,
                clear_wireguard,
                transport,
                user,
                identity_file,
                host_keys,
                clear_host_keys,
                mosh_server,
                mosh_ports,
            } => remote::edit(remote::EditOptions {
                name,
                ssh,
                icon,
                wireguard,
                clear_wireguard,
                transport: transport.map(Into::into),
                user,
                identity_file,
                host_keys,
                clear_host_keys,
                mosh_server,
                mosh_ports,
            }),
            RemoteCmd::Status { name, probe } => remote::status(name.as_deref(), probe, json),
            RemoteCmd::Install { name, yes, no } => {
                remote::install_cmd(&name, if yes { Some(true) } else { no.then_some(false) })
            }
            RemoteCmd::Doctor { name, fix, yes } => {
                remote::doctor_cmd(name.as_deref(), fix, yes.then_some(true), json)
            }
            RemoteCmd::Ports { name } => remote::ports_cmd(&name, json),
            RemoteCmd::Forwards { name } => {
                // The daemon that is running has the app's list; none is started to say so.
                let client = connect(false).map_err(|e| {
                    format!(
                        "the forwards are the Thurm app's, and its daemon is not reachable: {e}"
                    )
                })?;
                remote::forwards_cmd(&client, name.as_deref(), json)
            }
            RemoteCmd::Forward {
                name,
                target,
                local,
                no_open,
                ssh_agent,
            } => {
                if ssh_agent {
                    remote::forward_ssh_agent_cmd(&name, json)
                } else {
                    let target = target.ok_or("specify PORT|URL or --ssh-agent")?;
                    remote::forward_cmd(&name, &target, local, !no_open, json)
                }
            }
            RemoteCmd::Discover {
                all,
                include_plain,
                timeout_ms,
                add,
                yes,
                no,
            } => remote::discover_cmd(remote::DiscoverOptions {
                all,
                include_plain,
                timeout_ms,
                add,
                assume: if yes { Some(true) } else { no.then_some(false) },
                json,
            }),
        },
        Cmd::Handoff {
            preset,
            branch,
            path,
            list,
            fetch,
            cleanup,
            force,
        } => remote::handoff_cmd(
            remote::HandoffOptions {
                remote,
                preset,
                branch,
                path,
                list,
                fetch,
                cleanup,
                force,
            },
            json,
        ),
        Cmd::Task { action } => task::run(action, json, remote.as_deref()),
        Cmd::PaneId => {
            println!("{}", current_pane(None)?);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::ConfigPath => {
            println!("{}", thurm_config::config_path().display());
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Notify { title, body } => {
            let body = body.join(" ");
            let seq = format!(
                "\x1b]777;notify;{};{}\x1b\\",
                sanitize(&title),
                sanitize(&body)
            );
            // Write to the controlling terminal so it works even with stdout redirected.
            match std::fs::OpenOptions::new().write(true).open("/dev/tty") {
                Ok(mut tty) => tty.write_all(seq.as_bytes())?,
                Err(_) => std::io::stdout().write_all(seq.as_bytes())?,
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Do {
            file,
            args,
            with_modules,
        } => ext::script(remote.as_deref(), &file, args, with_modules, json),
        Cmd::Plugin { action } if action.local() => {
            if remote.is_some() {
                return Err("this works on this machine's plugins; drop --remote".into());
            }
            ext::plugin_local(action, json)
        }
        Cmd::Daemon { action } => daemon_cmd(&action, json),
        Cmd::AgentHook { agent, event } => {
            agent_hook(agent, event);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Hooks { action, agent } => hooks_cmd(&action, agent.as_deref(), json),
        Cmd::Skill { action } => skill::run(action, json),
        Cmd::Migrate(args) => migrate::run(args, json),
        Cmd::Mcp(args) => mcp::run(args, remote.as_deref()),
        Cmd::Theme { spec: None } => {
            let cfg = thurm_config::Config::load()?;
            let current = cfg.theme_spec();
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "current": current, "themes": thurm_config::theme_list() })
                );
            } else {
                for t in thurm_config::theme_list() {
                    let mark = if t.name == current.light || t.name == current.dark {
                        "*"
                    } else {
                        " "
                    };
                    let kind = if t.dark { "dark" } else { "light" };
                    println!("{mark} {:<20} {kind}", t.name);
                }
                println!("\ncurrent: {current}");
            }
            Ok(ExitCode::SUCCESS)
        }
        cmd => {
            let client = match &remote {
                Some(name) => remote::connect_remote(name)?,
                None => connect(true)?,
            };
            run_connected(&client, cmd, json, remote.as_deref())
        }
    }
}

fn sanitize(s: &str) -> String {
    s.chars().filter(|c| !c.is_control() && *c != ';').collect()
}

/// Control and invisible/bidi formatting characters, escaped wherever OSC 7577 commands are
/// displayed (a reported argument could otherwise hide text or visually reorder the command).
fn resume_display_escaped(c: char) -> bool {
    matches!(
        c,
        '\u{0000}'..='\u{001F}'
            | '\u{007F}'..='\u{009F}'
            | '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
    )
}

/// Escapes control and invisible/bidi formatting characters when displaying OSC 7577 commands.
fn escape_resume_display(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if resume_display_escaped(c) {
            out.push_str(&format!("\\u{{{:04X}}}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

/// Serialized JSON with every [`resume_display_escaped`] character the serializer left literal
/// written as a `\uXXXX` escape instead: the same JSON value, safe to view. The serializer
/// escapes C0 controls inside strings itself, so the ones left are the layout's own whitespace;
/// the rest can only occur inside strings (the structure is ASCII), and all are in the BMP.
fn escape_resume_json(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        if c > '\u{001F}' && resume_display_escaped(c) {
            out.push_str(&format!("\\u{:04x}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

/// One resume argument for display, its boundaries visible: quoted shell-style unless it is
/// non-empty and plain, with control and invisible characters escaped inside.
fn quote_resume_arg(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if plain {
        arg.to_owned()
    } else {
        format!("'{}'", escape_resume_display(&arg.replace('\'', "'\\''")))
    }
}

fn daemon_cmd(action: &str, json: bool) -> R {
    match action {
        "status" => match connect(false).and_then(|c| match c.request(Request::ListPanes) {
            // A daemon whose answer cannot be read is running but incompatible, so that
            // `thurm remote install` still upgrades it. Other failures are errors.
            Err(ClientError::Daemon(e)) if e == thurm_client::UNREADABLE_ANSWER => {
                Err(ClientError::Daemon(e))
            }
            listed => Ok((c, listed)),
        }) {
            Ok((c, listed)) => {
                let hello = c.hello.lock().clone();
                let panes = match listed? {
                    Response::Panes(p) => p.len(),
                    _ => 0,
                };
                if let Some(Response::Hello {
                    daemon_pid,
                    restored,
                    build,
                    ..
                }) = hello
                {
                    let current = build == thurm_proto::BUILD;
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({"running": true, "pid": daemon_pid, "panes": panes, "restored": restored, "build": build, "current": current})
                        );
                    } else {
                        println!(
                            "thurmd {build} running (pid {daemon_pid}), {panes} panes{}",
                            if restored { ", restored session" } else { "" }
                        );
                        if !current {
                            println!(
                                "this thurm is {}; `thurm daemon upgrade` switches the daemon to it",
                                thurm_proto::BUILD
                            );
                        }
                    }
                }
                Ok(ExitCode::SUCCESS)
            }
            Err(ClientError::Daemon(e)) => {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"running": true, "compatible": false, "error": e})
                    );
                } else {
                    println!(
                        "thurmd running but incompatible ({e}); `thurm daemon upgrade` replaces it"
                    );
                }
                Ok(ExitCode::from(4))
            }
            Err(_) => {
                if json {
                    println!("{}", serde_json::json!({"running": false}));
                } else {
                    println!("thurmd not running");
                }
                Ok(ExitCode::from(3))
            }
        },
        "start" => {
            connect(true)?;
            println!("thurmd running");
            Ok(ExitCode::SUCCESS)
        }
        "stop" => {
            match connect(false) {
                Ok(c) => {
                    c.request(Request::Shutdown { kill_panes: true })?;
                }
                // A daemon from another Thurm version refuses the handshake: signal it.
                Err(ClientError::Daemon(_)) => {
                    let pid = thurm_client::terminate_daemon(&thurm_config::socket_path())?;
                    println!("thurmd (pid {pid}, another version) stopped (session saved)");
                    return Ok(ExitCode::SUCCESS);
                }
                Err(e) => return Err(e.into()),
            }
            println!("thurmd stopped (session saved)");
            Ok(ExitCode::SUCCESS)
        }
        "upgrade" => {
            let daemon = find_daemon().ok_or("thurmd not found next to thurm or on PATH")?;
            let socket = thurm_config::socket_path();
            match thurm_client::upgrade_daemon(&socket, &daemon) {
                Ok(pid) => println!(
                    "thurmd {} running (pid {pid}); panes kept",
                    thurm_proto::BUILD
                ),
                Err(thurm_client::UpgradeError::TooOld(v)) => {
                    let pid = thurm_client::terminate_daemon(&socket)?;
                    connect(true)?;
                    println!(
                        "thurmd (pid {pid}, protocol {v}) predates in-place upgrades: restarted \
                         it (layout, scrollback and working directories restored)"
                    );
                }
                Err(e) => return Err(e.into()),
            }
            Ok(ExitCode::SUCCESS)
        }
        "install-launchd" => {
            let daemon = find_daemon().ok_or("thurmd not found next to thurm or on PATH")?;
            let path = launchd_plist_path();
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let log = thurm_config::state_dir().join("thurmd.log");
            // The default socket is left to the daemon to work out at each login (it moved
            // once already); an explicit THURM_SOCKET is passed on.
            let socket = std::env::var_os("THURM_SOCKET").map(std::path::PathBuf::from);
            std::fs::write(&path, launchd_plist(&daemon, socket.as_deref(), &log))?;
            let domain = format!("gui/{}", unsafe { libc_getuid() });
            // Replace a previous registration, then load (starts it now and at every login).
            let _ = std::process::Command::new("launchctl")
                .args(["bootout", &domain])
                .arg(&path)
                .status();
            let ok = std::process::Command::new("launchctl")
                .args(["bootstrap", &domain])
                .arg(&path)
                .status()
                .is_ok_and(|s| s.success());
            println!(
                "{} {} ({})",
                LAUNCHD_LABEL,
                if ok {
                    "installed and started"
                } else {
                    "installed; load it with launchctl"
                },
                path.display()
            );
            Ok(ExitCode::SUCCESS)
        }
        "uninstall-launchd" => {
            let path = launchd_plist_path();
            let domain = format!("gui/{}", unsafe { libc_getuid() });
            let _ = std::process::Command::new("launchctl")
                .args(["bootout", &domain])
                .arg(&path)
                .status();
            match std::fs::remove_file(&path) {
                Ok(()) => {
                    println!("{LAUNCHD_LABEL} removed; the running daemon keeps its sessions")
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    println!("{LAUNCHD_LABEL} is not installed")
                }
                Err(e) => return Err(e.into()),
            }
            Ok(ExitCode::SUCCESS)
        }
        "install-systemd" => {
            let daemon = find_daemon().ok_or("thurmd not found next to thurm or on PATH")?;
            let path = systemd_unit_path();
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let socket = std::env::var_os("THURM_SOCKET").map(std::path::PathBuf::from);
            std::fs::write(&path, systemd_unit(&daemon, socket.as_deref())?)?;
            let systemctl = |args: &[&str]| {
                std::process::Command::new("systemctl")
                    .arg("--user")
                    .args(args)
                    .status()
                    .is_ok_and(|s| s.success())
            };
            if !systemctl(&["daemon-reload"]) {
                return Err(format!(
                    "wrote {}, but systemctl --user daemon-reload failed",
                    path.display()
                )
                .into());
            }
            // Enabled for the next login; a daemon running now keeps serving its sessions.
            if !systemctl(&["enable", SYSTEMD_UNIT]) {
                eprintln!(
                    "thurm: wrote {}, but systemctl --user enable {SYSTEMD_UNIT} failed; \
                     enable it yourself to start thurmd at login",
                    path.display()
                );
                return Ok(ExitCode::FAILURE);
            }
            println!("{SYSTEMD_UNIT} installed and enabled ({})", path.display());
            // Without a daemon answering, start it now: the unit is enabled for the next login only.
            if thurm_client::daemon_pid(&thurm_config::socket_path()).is_none() {
                if systemctl(&["start", SYSTEMD_UNIT]) {
                    println!("{SYSTEMD_UNIT} started");
                } else {
                    eprintln!(
                        "thurm: systemctl --user start {SYSTEMD_UNIT} failed; start it yourself"
                    );
                    return Ok(ExitCode::FAILURE);
                }
            }
            // Without logind (or loginctl), there is nothing to say about lingering.
            let user = std::env::var("USER").unwrap_or_default();
            if let Ok(out) = std::process::Command::new("loginctl")
                .args(["show-user", &user, "-p", "Linger", "--value"])
                .output()
                && out.status.success()
                && !user.is_empty()
                && let Some(warning) = linger_warning(&user, &String::from_utf8_lossy(&out.stdout))
            {
                eprintln!("thurm: {warning}");
            }
            Ok(ExitCode::SUCCESS)
        }
        "uninstall-systemd" => {
            let path = systemd_unit_path();
            let systemctl = |args: &[&str]| {
                std::process::Command::new("systemctl")
                    .arg("--user")
                    .args(args)
                    .status()
                    .is_ok_and(|s| s.success())
            };
            if !path.exists() {
                println!("{SYSTEMD_UNIT} is not installed");
                return Ok(ExitCode::SUCCESS);
            }
            // Disabled first: removing the file would leave the login symlink behind.
            if !systemctl(&["disable", SYSTEMD_UNIT]) {
                return Err(format!(
                    "systemctl --user disable {SYSTEMD_UNIT} failed; {} is still installed",
                    path.display()
                )
                .into());
            }
            std::fs::remove_file(&path)?;
            if !systemctl(&["daemon-reload"]) {
                return Err("removed the unit, but systemctl --user daemon-reload failed".into());
            }
            println!("{SYSTEMD_UNIT} removed; the running daemon keeps its sessions");
            Ok(ExitCode::SUCCESS)
        }
        _ => unreachable!(),
    }
}

const SYSTEMD_UNIT: &str = "thurmd.service";

/// The warning for `user` when `loginctl show-user … -p Linger --value` printed `linger`, unless
/// lingering is on.
fn linger_warning(user: &str, linger: &str) -> Option<String> {
    (linger.trim() != "yes").then(|| {
        format!(
            "lingering is off for {user}: {}; to keep it running, run: sudo loginctl enable-linger {user}",
            thurm_remote::doctor::LINGER_OFF
        )
    })
}

fn systemd_unit_path() -> std::path::PathBuf {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
        });
    config.join("systemd/user").join(SYSTEMD_UNIT)
}

/// A user unit that starts `thurmd` at login, in the foreground. Not restarted, so
/// `thurm daemon stop` stops it until the next login (like the macOS LaunchAgent).
fn systemd_unit(
    daemon: &std::path::Path,
    socket: Option<&std::path::Path>,
) -> Result<String, String> {
    let mut exec = format!("{} --foreground", systemd_quote(daemon)?);
    if let Some(s) = socket {
        exec.push_str(&format!(" --socket {}", systemd_quote(s)?));
    }
    Ok(format!(
        "[Unit]\nDescription=Thurm session daemon\n\n[Service]\nType=simple\nExecStart={exec}\nRestart=no\n\n[Install]\nWantedBy=default.target\n"
    ))
}

/// One `ExecStart=` item: double-quoted, with systemd's escapes, `%` specifiers and `$`
/// variable expansion turned off. Control characters are refused: a line break would end the
/// directive and start another.
fn systemd_quote(path: &std::path::Path) -> Result<String, String> {
    // Not lossy: a replaced byte would name another file.
    let s = path
        .to_str()
        .ok_or_else(|| format!("{path:?}: a systemd unit needs a UTF-8 path"))?;
    if s.chars().any(char::is_control) {
        return Err(format!(
            "{path:?}: control characters cannot go in a systemd unit"
        ));
    }
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            '$' => out.push_str("$$"),
            c => out.push(c),
        }
    }
    out.push('"');
    Ok(out)
}

const LAUNCHD_LABEL: &str = "com.thurm.daemon";
const APP_BUNDLE_ID: &str = "com.thurm.terminal";

unsafe extern "C" {
    #[link_name = "getuid"]
    fn libc_getuid() -> u32;
}

fn launchd_plist_path() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
        .join("Library/LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist"))
}

/// A LaunchAgent that starts `thurmd` at login. It runs in the foreground (launchd tracks the
/// pid) and is not kept alive, so `thurm daemon stop` stops it until the next login.
fn launchd_plist(
    daemon: &std::path::Path,
    socket: Option<&std::path::Path>,
    log: &std::path::Path,
) -> String {
    let esc = |p: &std::path::Path| {
        p.display()
            .to_string()
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCHD_LABEL}</string>
    <key>AssociatedBundleIdentifiers</key>
    <array>
        <string>{APP_BUNDLE_ID}</string>
    </array>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
        <string>--foreground</string>{}
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>StandardErrorPath</key>
    <string>{}</string>
</dict>
</plist>
"#,
        esc(daemon),
        socket.map_or_else(String::new, |s| format!(
            "\n        <string>--socket</string>\n        <string>{}</string>",
            esc(s)
        )),
        esc(log)
    )
}

fn pane_size_default() -> PaneSize {
    let cfg = thurm_config::Config::load().unwrap_or_default();
    PaneSize {
        cols: cfg.window.columns,
        rows: cfg.window.rows,
        ..Default::default()
    }
}

/// `remote`: the host `c` is connected to, with --remote.
fn run_connected(c: &Client, cmd: Cmd, json: bool, remote: Option<&str>) -> R {
    match cmd {
        Cmd::Agent { action } => return agent::run(c, action, json),
        Cmd::Action { action } => return ext::action(c, action, json),
        Cmd::Plugin { action } => return ext::plugin(c, action, json, remote),
        Cmd::Open {
            pane,
            leaf,
            app,
            verbose,
            targets,
        } => {
            return open::run(
                c,
                pane,
                leaf,
                app.as_deref(),
                &targets,
                json,
                remote.is_some(),
                verbose,
            );
        }
        Cmd::Todo(args) => return todo::run(c, args, json),
        Cmd::Browser(args) => return browser::run(c, args, json),
        Cmd::Diff(args) => return diff::run_diff(c, args, json),
        Cmd::Commits(args) => return diff::run_commits(c, args, json),
        Cmd::Replay { action } => return replay::run(c, action, json),
        Cmd::List => {
            let panes = list(c)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&panes_json(&panes))?);
            } else {
                let me = std::env::var(ENV_PANE_ID)
                    .ok()
                    .and_then(|v| v.parse::<PaneId>().ok());
                println!(
                    "{:<5} {:<8} {:<9} {:<24} {:<18} CWD",
                    "ID", "PID", "SIZE", "TITLE", "AGENT"
                );
                for p in panes {
                    let agent = p
                        .agent
                        .as_ref()
                        .map(|a| format!("{} ({:?})", a.name, a.status))
                        .unwrap_or_default();
                    println!(
                        "{:<5} {:<8} {:<9} {:<24} {:<18} {}",
                        format!("{}{}", p.id, if Some(p.id) == me { "*" } else { "" }),
                        p.pid.map(|p| p.to_string()).unwrap_or_default(),
                        format!("{}x{}", p.size.cols, p.size.rows),
                        truncate(&p.title, 24),
                        truncate(&agent, 18),
                        p.cwd.unwrap_or_default()
                    );
                }
            }
        }
        Cmd::Info { pane } => {
            let pane = current_pane(pane)?;
            match c.request(Request::PaneInfo { pane })? {
                Response::PaneInfo(p) => {
                    let mut info = pane_json(&p);
                    // From a daemon that has them.
                    if let Ok(Response::PaneModes(m)) = c.request(Request::PaneModes { pane }) {
                        info["alt_screen"] = m.alt_screen.into();
                        info["mouse"] = m.mouse.into();
                        info["bracketed_paste"] = m.bracketed_paste.into();
                        info["focus_reports"] = m.focus_reports.into();
                    }
                    if let Ok(Response::FocusHistory(h)) = c.request(Request::FocusHistory) {
                        info["focused"] = h.iter().any(|r| r.pane == pane && r.focused).into();
                    }
                    println!("{}", serde_json::to_string_pretty(&info)?)
                }
                other => return Err(format!("unexpected response {other:?}").into()),
            }
        }
        Cmd::NewTab {
            pane,
            cwd,
            window,
            hold,
            background,
            title,
            wait,
            command,
        } => {
            let inherit = current_pane(pane).ok();
            // `--wait` reads the exit status from the held pane, then closes it.
            let pane = create(c, command, cwd, inherit, hold || wait, None)?;
            let plain = UiCommand::NewTab {
                pane,
                new_window: window,
            };
            if !window {
                open(
                    c,
                    plain,
                    UiCommand::Open {
                        pane,
                        split: None,
                        target: inherit,
                        new_window: false,
                        percent: None,
                        background,
                    },
                );
            } else {
                show(c, plain);
            }
            if let Some(title) = title {
                let _ = ui(
                    c,
                    UiCommand::SetTabTitle {
                        pane,
                        title: (!title.is_empty()).then_some(title),
                    },
                );
            }
            return opened(c, pane, wait, hold, json);
        }
        Cmd::Split {
            dir,
            pane,
            cwd,
            hold,
            size,
            background,
            wait,
            command,
        } => {
            let target = current_pane(pane).ok();
            let new = create(c, command, cwd, target, hold || wait, None)?;
            let plain = UiCommand::Split {
                target,
                pane: new,
                dir: dir.into(),
            };
            if background || size.is_some() {
                open(
                    c,
                    plain,
                    UiCommand::Open {
                        pane: new,
                        split: Some(dir.into()),
                        target,
                        new_window: false,
                        percent: size,
                        background,
                    },
                );
            } else {
                show(c, plain);
            }
            return opened(c, new, wait, hold, json);
        }
        Cmd::Zoom { pane, on, off } => {
            let pane = current_pane(pane)?;
            let zoom = if on {
                Some(true)
            } else if off {
                Some(false)
            } else {
                None
            };
            layout_ui(c, UiCommand::Zoom { pane, zoom })?;
        }
        Cmd::Wall { pane, on, off } => {
            let pane = current_pane(pane)?;
            let on = if on {
                Some(true)
            } else if off {
                Some(false)
            } else {
                None
            };
            layout_ui(c, UiCommand::AgentWall { pane, on })?;
        }
        Cmd::Float {
            pane,
            on,
            off,
            minimize,
            restore,
            place,
        } => {
            let pane = current_pane(pane)?;
            let place = float_place(&place, pane, current_pane(None).ok())?;
            check_anchor(c, place.as_ref(), Some(pane))?;
            // One command with its place: placing first would float and focus the pane.
            if minimize || restore {
                let minimized = minimize;
                layout_ui(
                    c,
                    UiCommand::MinimizeFloating {
                        pane,
                        minimized,
                        place,
                    },
                )?;
                return Ok(ExitCode::SUCCESS);
            }
            if let Some(place) = place {
                layout_ui(c, UiCommand::PlaceFloating { pane, place })?;
                return Ok(ExitCode::SUCCESS);
            }
            let on = if on {
                Some(true)
            } else if off {
                Some(false)
            } else {
                None
            };
            layout_ui(c, UiCommand::Float { pane, on })?;
        }
        Cmd::NewFloat {
            pane,
            cwd,
            hold,
            background,
            wait,
            minimized,
            place,
            command,
        } => {
            // The app floats it in the frontmost tab when `--pane` names none: refuse that first.
            if let Some(p) = pane
                && pane_info(c, p).is_none()
            {
                return Err(format!("no pane {p}").into());
            }
            let place = place.place(|| {
                current_pane(pane)
                    .map_err(|_| "--cells needs a pane to count from: pass --anchor".to_string())
            })?;
            check_anchor(c, place.as_ref(), pane)?;
            // Placed in cells without `--pane`: on the anchor's tab, so the pane starts like its
            // other panes (cwd, size) rather than like the current one.
            let target = match place.as_ref().and_then(FloatPlace::anchor) {
                Some(anchor) if pane.is_none() => Some(anchor),
                _ => current_pane(pane).ok(),
            };
            let new = create(c, command, cwd, target, hold || wait, None)?;
            let background = background || minimized;
            if minimized {
                let cmd = UiCommand::OpenFloatingMinimized {
                    pane: new,
                    target,
                    place,
                };
                match ui(c, cmd) {
                    Ok(()) => return opened(c, new, wait, hold, json),
                    Err(e) if e == thurm_proto::LAYOUT_NO_WINDOW => {
                        eprintln!("thurm: pane created but not shown: {e}");
                        return opened(c, new, wait, hold, json);
                    }
                    Err(e) => eprintln!("thurm: {e}; opening it in the background, not minimized"),
                }
            }
            if let Some(place) = place {
                match ui(
                    c,
                    UiCommand::OpenFloatingAt {
                        pane: new,
                        target,
                        place,
                        background,
                    },
                ) {
                    Ok(()) => return opened(c, new, wait, hold, json),
                    Err(e) if e == thurm_proto::LAYOUT_NO_WINDOW => {
                        eprintln!("thurm: pane created but not shown: {e}");
                        return opened(c, new, wait, hold, json);
                    }
                    Err(e) => eprintln!("thurm: {e}; floating it where new floating panes go"),
                }
            }
            open(
                c,
                UiCommand::Split {
                    target,
                    pane: new,
                    dir: SplitDir::Right,
                },
                UiCommand::OpenFloating {
                    pane: new,
                    target,
                    background,
                },
            );
            return opened(c, new, wait, hold, json);
        }
        Cmd::Dock { pane } => {
            let pane = current_pane(pane)?;
            layout_ui(
                c,
                UiCommand::Float {
                    pane,
                    on: Some(false),
                },
            )?;
        }
        Cmd::Move {
            pane,
            to,
            dir,
            size,
        } => {
            let pane = current_pane(pane)?;
            if pane == to {
                return Err("a pane can't move next to itself".into());
            }
            layout_ui(
                c,
                UiCommand::MovePane {
                    pane,
                    target: to,
                    dir: dir.into(),
                    percent: size,
                },
            )?;
        }
        Cmd::Swap { pane, with } => {
            let pane = current_pane(pane)?;
            if pane != with {
                layout_ui(c, UiCommand::SwapPanes { a: pane, b: with })?;
            }
        }
        Cmd::Focused { history } => {
            let Response::FocusHistory(records) = c.request(Request::FocusHistory)? else {
                return Err("unexpected response".into());
            };
            let record = |r: &thurm_proto::FocusRecord| serde_json::json!({"pane": r.pane, "focused": r.focused, "since_ms": r.since_ms});
            if history {
                if json {
                    let list: Vec<_> = records.iter().map(record).collect();
                    println!("{}", serde_json::to_string_pretty(&list)?);
                } else {
                    println!("{:<6} {:<8} SINCE", "PANE", "FOCUSED");
                    for r in &records {
                        println!(
                            "{:<6} {:<8} {}",
                            r.pane,
                            if r.focused { "yes" } else { "" },
                            ago(r.since_ms)
                        );
                    }
                }
            } else {
                let Some(r) = records.first() else {
                    return Err("no pane has had focus in the app yet".into());
                };
                if json {
                    println!("{}", record(r));
                } else {
                    println!("{}", r.pane);
                }
            }
        }
        Cmd::Complete { pane } => {
            let pane = current_pane(pane)?;
            let Response::Completions(c) = c.request(Request::Complete { pane })? else {
                return Err("unexpected response".into());
            };
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "word": c.word,
                        "items": c.items.iter().map(|i| serde_json::json!({
                            "text": i.text, "kind": format!("{:?}", i.kind), "description": i.description,
                        })).collect::<Vec<_>>(),
                    })
                );
            } else {
                println!("word: {:?}", c.word);
                for i in &c.items {
                    println!(
                        "{:<40} {:<10} {}",
                        i.text,
                        format!("{:?}", i.kind),
                        i.description.as_deref().unwrap_or("")
                    );
                }
            }
        }
        Cmd::Resume { pane, all } => {
            let target = if all {
                None
            } else {
                pane.or_else(|| {
                    (!remote_mode())
                        .then(|| std::env::var(ENV_PANE_ID).ok()?.parse().ok())
                        .flatten()
                })
            };
            let list: Vec<thurm_proto::PaneResumeRecordsV2> =
                if c.has_capability(thurm_proto::CAP_PROGRAM_RESUME_V2) {
                    let Response::ResumeRecordsV2(list) =
                        c.request(Request::ResumeRecordsV2 { pane: target })?
                    else {
                        return Err("unexpected response".into());
                    };
                    if json {
                        println!(
                            "{}",
                            escape_resume_json(&serde_json::to_string_pretty(&list)?)
                        );
                        return Ok(ExitCode::SUCCESS);
                    }
                    list
                } else {
                    let Response::ResumeRecords(list) =
                        c.request(Request::ResumeRecords { pane: target })?
                    else {
                        return Err("unexpected response".into());
                    };
                    if json {
                        println!(
                            "{}",
                            escape_resume_json(&serde_json::to_string_pretty(&list)?)
                        );
                        return Ok(ExitCode::SUCCESS);
                    }
                    list.into_iter()
                        .map(|p| thurm_proto::PaneResumeRecordsV2 {
                            pane: p.pane,
                            records: p
                                .records
                                .into_iter()
                                .map(|r| thurm_proto::ResumeRecordInfoV2 {
                                    pid: r.pid,
                                    process_name: r.process_name,
                                    argv: r.argv,
                                    cwd: r.cwd,
                                    cwd_from_report: r.cwd_from_report,
                                    first_process: r.first_process,
                                    reported_at: r.reported_at,
                                    chosen: r.chosen,
                                    trusted: r.trusted,
                                    rule: r.rule,
                                    untrusted_reason: r.untrusted_reason,
                                    detected: false,
                                    env_keys: Vec::new(),
                                })
                                .collect(),
                        })
                        .collect()
                };
            let mut any = false;
            println!(
                "{:<5} {:<7} {:<7} {:<18} COMMAND",
                "PANE", "PID", "CHOSEN", "TRUST"
            );
            for p in &list {
                for r in &p.records {
                    any = true;
                    let chosen = if r.chosen { "*" } else { "-" };
                    let trust = if r.trusted {
                        match &r.rule {
                            Some(rule) => format!("trusted ({})", escape_resume_display(rule)),
                            None => "trusted".into(),
                        }
                    } else {
                        format!(
                            "untrusted ({})",
                            r.untrusted_reason.as_deref().unwrap_or("unknown")
                        )
                    };
                    let cmd = r
                        .argv
                        .iter()
                        .map(|a| quote_resume_arg(a))
                        .collect::<Vec<_>>()
                        .join(" ");
                    println!(
                        "{:<5} {:<7} {:<7} {:<18} {cmd}",
                        p.pane, r.pid, chosen, trust
                    );
                }
            }
            if !any {
                println!("(no program resume records)");
            }
        }
        Cmd::Procs { pane, ports } => {
            let Response::Processes(list) = c.request(Request::Processes { pane })? else {
                return Err("unexpected response".into());
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!(list
                    .iter()
                    .map(|p| serde_json::json!({
                        "pane": p.pane,
                        "processes": p.processes.iter().map(|e| serde_json::json!({
                            "pid": e.pid, "ppid": e.ppid, "command": e.command, "ports": e.ports,
                        })).collect::<Vec<_>>(),
                    }))
                    .collect::<Vec<_>>()))?
                );
            } else {
                println!("{:<5} {:<7} {:<14} COMMAND", "PANE", "PID", "PORTS");
                for p in &list {
                    for e in p.processes.iter().filter(|e| !ports || !e.ports.is_empty()) {
                        let ps = e
                            .ports
                            .iter()
                            .map(u16::to_string)
                            .collect::<Vec<_>>()
                            .join(",");
                        let cmd: String = e.command.chars().take(100).collect();
                        println!("{:<5} {:<7} {:<14} {cmd}", p.pane, e.pid, ps);
                    }
                }
            }
        }
        Cmd::Fork { pane, split } => {
            let src = current_pane(pane)?;
            let size = pane_info(c, src)
                .map(|i| i.size)
                .unwrap_or_else(pane_size_default);
            let new = match c.request(Request::CreatePane(CreatePane {
                size,
                fork_from: Some(src),
                ..Default::default()
            }))? {
                Response::PaneCreated { pane } => pane,
                other => return Err(format!("unexpected response: {other:?}").into()),
            };
            match split {
                Some(d) => show(
                    c,
                    UiCommand::Split {
                        target: Some(src),
                        pane: new,
                        dir: d.into(),
                    },
                ),
                None => open(
                    c,
                    UiCommand::NewTab {
                        pane: new,
                        new_window: false,
                    },
                    UiCommand::Open {
                        pane: new,
                        split: None,
                        target: Some(src),
                        new_window: false,
                        percent: None,
                        background: false,
                    },
                ),
            }
            print_pane(new, json);
        }
        Cmd::Launch { preset, split, cwd } => {
            let target = current_pane(None).ok();
            let new = create(c, Vec::new(), cwd, target, false, Some(preset))?;
            match split {
                Some(d) => show(
                    c,
                    UiCommand::Split {
                        target,
                        pane: new,
                        dir: d.into(),
                    },
                ),
                None => open(
                    c,
                    UiCommand::NewTab {
                        pane: new,
                        new_window: false,
                    },
                    UiCommand::Open {
                        pane: new,
                        split: None,
                        target,
                        new_window: false,
                        percent: None,
                        background: false,
                    },
                ),
            }
            print_pane(new, json);
        }
        Cmd::Presets => {
            if let Response::AgentPresets(p) = c.request(Request::ListAgentPresets)? {
                if json {
                    let v: Vec<_> = p
                        .iter()
                        .map(|p| serde_json::json!({"name": p.name, "command": p.command}))
                        .collect();
                    println!("{}", serde_json::to_string_pretty(&v)?);
                } else if p.is_empty() {
                    println!(
                        "no agent CLIs found on PATH (configure [agents] presets in the config)"
                    );
                } else {
                    for p in p {
                        println!("{:<20} {}", p.name, p.command.join(" "));
                    }
                }
            }
        }
        Cmd::Send {
            pane,
            no_enter,
            paste,
            text,
        } => {
            let pane = current_pane(pane)?;
            let s = if text.len() == 1 && text[0] == "-" {
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                buf
            } else {
                text.join(" ")
            };
            let typed = !s.is_empty();
            if paste {
                c.request(Request::Paste { pane, text: s })?;
            } else if typed {
                c.request(Request::Input {
                    pane,
                    data: s.into_bytes(),
                })?;
            }
            if !no_enter {
                // Agent TUIs (Claude Code) take a burst of input as a paste, and an Enter
                // inside it as a newline: send it on its own, once the text has landed.
                if typed {
                    std::thread::sleep(SEND_ENTER_DELAY);
                }
                c.request(Request::Input {
                    pane,
                    data: b"\r".to_vec(),
                })?;
            }
        }
        Cmd::SendKeys { pane, keys } => {
            let pane = current_pane(pane)?;
            let mut data = Vec::new();
            for k in &keys {
                data.extend(key_bytes(k).ok_or_else(|| format!("unknown key {k:?}"))?);
            }
            c.request(Request::Input { pane, data })?;
        }
        Cmd::Explain { pane } => {
            let pane = current_pane(pane)?;
            if let Response::Text(t) = c.request(Request::Explain { pane })? {
                if json {
                    println!("{}", serde_json::json!({"pane": pane, "text": t}));
                } else {
                    println!("{t}");
                }
            }
        }
        Cmd::Capture {
            pane,
            lines,
            scrollback,
            ansi,
        } => {
            let pane = current_pane(pane)?;
            if let Response::Text(t) = c.request(Request::Capture {
                pane,
                opts: CaptureOpts {
                    lines,
                    scrollback,
                    ansi,
                },
            })? {
                if json {
                    println!("{}", serde_json::json!({"pane": pane, "text": t}));
                } else {
                    print!("{t}");
                }
            }
        }
        Cmd::Wait {
            pane,
            idle,
            prompt,
            exit,
            r#match,
            agent_free,
            agent_done,
            agent_waiting,
            timeout,
        } => {
            let pane = current_pane(pane)?;
            let until = if let Some(ms) = idle {
                WaitCondition::Idle { quiet_ms: ms }
            } else if prompt {
                WaitCondition::Prompt
            } else if exit {
                WaitCondition::Exit
            } else if let Some(regex) = r#match {
                WaitCondition::Match { regex }
            } else if agent_free {
                WaitCondition::AgentFree
            } else if agent_done {
                WaitCondition::AgentStatus(thurm_proto::AgentStatus::Done)
            } else if agent_waiting {
                WaitCondition::AgentStatus(thurm_proto::AgentStatus::NeedsInput)
            } else {
                WaitCondition::Idle { quiet_ms: 1000 }
            };
            let timeout_ms = timeout.map(|s| (s * 1000.0) as u64);
            let outcome = match c.request(Request::Wait {
                pane,
                until,
                timeout_ms,
            })? {
                Response::Wait(o) => o,
                other => return Err(format!("unexpected response {other:?}").into()),
            };
            if json {
                println!(
                    "{}",
                    serde_json::json!({"pane": pane, "outcome": format!("{outcome:?}")})
                );
            }
            return Ok(match outcome {
                WaitOutcome::Satisfied => ExitCode::SUCCESS,
                WaitOutcome::Timeout => {
                    if !json {
                        eprintln!("thurm: timed out");
                    }
                    ExitCode::from(124)
                }
                WaitOutcome::Exited { code } => {
                    if !json {
                        eprintln!(
                            "thurm: pane exited ({})",
                            code.map(|c| c.to_string()).unwrap_or("?".into())
                        );
                    }
                    if exit {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::from(2)
                    }
                }
            });
        }
        Cmd::Agents => {
            let panes: Vec<PaneInfo> = list(c)?.into_iter().filter(|p| p.agent.is_some()).collect();
            if json {
                println!("{}", serde_json::to_string_pretty(&panes_json(&panes))?);
            } else if panes.is_empty() {
                println!("no agents running");
            } else {
                for p in panes {
                    let a = p.agent.unwrap();
                    println!(
                        "{:<5} {:<16} {:<11} {}",
                        p.id,
                        a.name,
                        format!("{:?}", a.status),
                        p.cwd.unwrap_or_default()
                    );
                }
            }
        }
        Cmd::Focus { pane } => {
            c.request(Request::Ui(UiCommand::Focus { pane }))?;
        }
        Cmd::Equalize { pane } => {
            let pane = current_pane(pane)?;
            c.request(Request::Ui(UiCommand::Equalize { pane }))?;
        }
        Cmd::Close {
            panes,
            pane_flag,
            undoable,
        } => {
            let targets = resolve_close_panes(panes, pane_flag)?;
            let supports_undo = c.has_capability(thurm_proto::CAP_UNDO_CLOSE);
            for req in build_close_requests(&targets, undoable, supports_undo)? {
                c.request(req)?;
            }
        }
        Cmd::UndoClose => {
            if !c.has_capability(thurm_proto::CAP_UNDO_CLOSE) {
                return Err(
                    "daemon does not support undo-close (missing undo_close capability)".into(),
                );
            }
            match c.request(Request::UndoClose)? {
                Response::UndoRestored { panes } => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&panes_json(&panes))?);
                    } else {
                        for p in &panes {
                            println!("{}", p.id);
                        }
                    }
                }
                other => {
                    return Err(format!("unexpected response {other:?}").into());
                }
            }
        }
        Cmd::Title { pane, title } => {
            let pane = current_pane(pane)?;
            let t = title.join(" ");
            c.request(Request::Ui(UiCommand::SetTabTitle {
                pane,
                title: (!t.is_empty()).then_some(t),
            }))?;
        }
        Cmd::Workspace {
            action: WorkspaceCmd::Rename { pane, name },
        } => {
            let pane = current_pane(pane)?;
            let name = name.join(" ").trim().to_owned();
            if name.is_empty() {
                return Err("workspace name is empty".into());
            }
            c.request(Request::Ui(UiCommand::RenameWorkspace { pane, name }))?;
        }
        Cmd::Scroll { pane, to } => {
            let pane = current_pane(pane)?;
            let scroll = match to.as_str() {
                "up" => ScrollCmd::PageUp,
                "down" => ScrollCmd::PageDown,
                "top" => ScrollCmd::Top,
                "bottom" => ScrollCmd::Bottom,
                "prev-prompt" => ScrollCmd::PrevPrompt,
                _ => ScrollCmd::NextPrompt,
            };
            c.request(Request::Scroll { pane, scroll })?;
        }
        Cmd::Clear { pane } => {
            let pane = current_pane(pane)?;
            c.request(Request::ClearScrollback { pane })?;
        }
        Cmd::Layout { action } => return layouts::run(c, action),
        Cmd::Tailscale { action } => return tailscale::run(c, action, json),
        Cmd::Iroh { action } => return iroh::run_connected(c, action, json),
        Cmd::Share(args) => return share::run(c, args, json),
        Cmd::Ios { action } => return ios::run(c, action, current_pane(None).ok(), json),
        Cmd::Whoami => return tailscale::whoami(c, json),
        Cmd::Pair {
            name,
            address,
            link,
        } => return pair::run(c, name, address.as_deref(), link, json),
        Cmd::Reload => {
            c.request(Request::ReloadConfig)?;
            println!("configuration reloaded");
        }
        Cmd::Set { key, value } => {
            let literal = thurm_config::value_literal(&value);
            let resp = c.request(Request::SetSetting {
                key: key.clone(),
                value: literal,
            })?;
            println!("{key} = {value}");
            // The daemon writes its own config file; say so when it isn't ours.
            if let Response::Text(path) = resp
                && std::path::Path::new(&path) != thurm_config::config_path()
            {
                println!("(in {path}, the running daemon's config file)");
            }
        }
        Cmd::Theme { spec: Some(spec) } => {
            c.request(Request::SetTheme { spec: spec.clone() })?;
            println!("theme set to {spec}");
        }
        Cmd::Save => {
            c.request(Request::SaveSnapshot)?;
            println!("session saved");
        }
        Cmd::Attach { .. }
        | Cmd::PaneId
        | Cmd::ConfigPath
        | Cmd::SocketPath
        | Cmd::Completion { .. }
        | Cmd::RemoteInfo
        | Cmd::Remote { .. }
        | Cmd::Wireguard { .. }
        | Cmd::Handoff { .. }
        | Cmd::Task { .. }
        | Cmd::Notify { .. }
        | Cmd::Daemon { .. }
        | Cmd::Events { .. }
        | Cmd::Do { .. }
        | Cmd::AgentHook { .. }
        | Cmd::Hooks { .. }
        | Cmd::Skill { .. }
        | Cmd::Clip { .. }
        | Cmd::Cp { .. }
        | Cmd::Migrate(_)
        | Cmd::Mcp(_)
        | Cmd::Acp(_)
        | Cmd::Plain(_)
        | Cmd::Theme { spec: None }
        | Cmd::Emit(_) => unreachable!(),
    }
    Ok(ExitCode::SUCCESS)
}

/// The Mac app to start for the CLI at `exe`: the Thurm.app it is installed in
/// (`Thurm.app/Contents/Helpers/thurm`), also when run through a link to it such as
/// `~/.local/bin/thurm`. `None` for a standalone CLI, as on a host that runs only the daemon,
/// and for a CLI inside another app's bundle.
#[cfg(any(target_os = "macos", test))]
fn app_to_start(exe: &std::path::Path) -> Option<std::path::PathBuf> {
    let exe = std::fs::canonicalize(exe).ok()?;
    let helpers = exe.parent()?;
    let contents = helpers.parent()?;
    let bundle = contents.parent()?;
    if helpers.file_name()? != "Helpers"
        || contents.file_name()? != "Contents"
        || bundle.extension()? != "app"
    {
        return None;
    }
    let info = plist::Value::from_file(contents.join("Info.plist")).ok()?;
    let id = info.as_dictionary()?.get("CFBundleIdentifier")?.as_string()?;
    (id == APP_BUNDLE_ID).then(|| bundle.to_path_buf())
}

/// Sends `cmd` to the app, starting the app this CLI is installed in when no window is open.
/// The error is the daemon's last answer.
fn ui(c: &Client, cmd: UiCommand) -> Result<(), String> {
    let mut last = match c.request(Request::Ui(cmd.clone())) {
        Ok(_) => return Ok(()),
        Err(ClientError::Daemon(e)) if e != thurm_proto::LAYOUT_NO_WINDOW => return Err(e),
        Err(ClientError::Daemon(e)) => e,
        Err(e) => e.to_string(),
    };
    // No window is open: start the app. Only the one this CLI belongs to, by path: by bundle
    // identifier, macOS starts any copy it knows, and on a host that runs only the daemon that
    // app would replace the daemon with its own.
    #[cfg(target_os = "macos")]
    let launched = std::env::current_exe()
        .ok()
        .and_then(|exe| app_to_start(&exe))
        .is_some_and(|app| {
            std::process::Command::new("open")
                .arg(app)
                .status()
                .is_ok_and(|s| s.success())
        });
    #[cfg(not(target_os = "macos"))]
    let launched = false;
    // The app adopts panes it doesn't know as a background workspace: send the command again
    // once it is up, so the pane goes where it says (its own workspace, a tab).
    if launched {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(250));
            match c.request(Request::Ui(cmd.clone())) {
                Ok(_) => return Ok(()),
                // Up, and refusing it (an app too old for the command).
                Err(ClientError::Daemon(e)) if e != thurm_proto::LAYOUT_NO_WINDOW => {
                    return Err(e);
                }
                Err(ClientError::Daemon(e)) => last = e,
                Err(e) => last = e.to_string(),
            }
        }
    }
    Err(last)
}

/// [`ui`] for a new pane, saying so when it could not be shown.
fn show(c: &Client, cmd: UiCommand) {
    if let Err(e) = ui(c, cmd) {
        eprintln!("thurm: pane created but not shown: {e}");
    }
}

/// Shows a new pane with `cmd` (an `Open` with options), or with `plain` when the app or the
/// daemon predates it.
pub(crate) fn open(c: &Client, plain: UiCommand, cmd: UiCommand) {
    match ui(c, cmd) {
        Ok(()) => {}
        // No app came up: `plain` would not be shown either.
        Err(e) if e == thurm_proto::LAYOUT_NO_WINDOW => {
            eprintln!("thurm: pane created but not shown: {e}");
        }
        Err(e) => {
            eprintln!("thurm: {e}; opening it the usual way");
            show(c, plain);
        }
    }
}

/// A UI command that only newer apps carry out ([`UiCommand::needs_ui_layout`]): an older app
/// or daemon refuses it, and that is reported.
fn layout_ui(c: &Client, cmd: UiCommand) -> Result<(), ClientError> {
    c.request(Request::Ui(cmd)).map(|_| ())
}

/// After `new-tab` or `split`: prints the pane, and with `wait` waits for its command to exit
/// and exits with its status. The pane was held for that, so it closes here unless `hold`.
fn opened(c: &Client, pane: PaneId, wait: bool, hold: bool, json: bool) -> R {
    if !wait {
        print_pane(pane, json);
        return Ok(ExitCode::SUCCESS);
    }
    if !json {
        println!("{pane}");
        let _ = std::io::stdout().flush();
    }
    let code = match c.request(Request::Wait {
        pane,
        until: WaitCondition::Exit,
        timeout_ms: None,
    })? {
        Response::Wait(WaitOutcome::Exited { code }) => code,
        other => return Err(format!("unexpected response {other:?}").into()),
    };
    if !hold {
        let _ = c.request(Request::ClosePane { pane });
    }
    if json {
        println!("{}", serde_json::json!({"pane": pane, "exit_code": code}));
    }
    // A signal leaves no code: a failure all the same.
    Ok(ExitCode::from(code.map_or(1, |c| c.clamp(0, 255) as u8)))
}

fn ago(ms: u64) -> String {
    match ms / 1000 {
        s if s < 60 => format!("{s}s ago"),
        s if s < 3600 => format!("{}m ago", s / 60),
        s => format!("{}h ago", s / 3600),
    }
}

pub(crate) fn pane_info(c: &Client, pane: PaneId) -> Option<PaneInfo> {
    match c.request(Request::PaneInfo { pane }).ok()? {
        Response::PaneInfo(i) => Some(i),
        _ => None,
    }
}

pub(crate) fn create(
    c: &Client,
    command: Vec<String>,
    cwd: Option<String>,
    inherit: Option<PaneId>,
    hold: bool,
    agent_preset: Option<String>,
) -> Result<PaneId, Box<dyn std::error::Error>> {
    let cwd = cwd.or_else(|| {
        // Outside Thurm, default to the caller's directory (not a path on a remote host).
        (inherit.is_none() && !remote_mode())
            .then(|| {
                std::env::current_dir()
                    .ok()
                    .map(|d| d.display().to_string())
            })
            .flatten()
    });
    let req = CreatePane {
        command: (!command.is_empty()).then_some(command),
        cwd,
        env: Vec::new(),
        size: pane_size_default(),
        agent_preset,
        inherit_cwd_from: inherit,
        hold,
        fork_from: None,
    };
    match c.request(Request::CreatePane(req))? {
        Response::PaneCreated { pane } => Ok(pane),
        other => Err(format!("unexpected response {other:?}").into()),
    }
}

fn print_pane(pane: PaneId, json: bool) {
    if json {
        println!("{}", serde_json::json!({"pane": pane}));
    } else {
        println!("{pane}");
    }
}

fn list(c: &Client) -> Result<Vec<PaneInfo>, ClientError> {
    match c.request(Request::ListPanes)? {
        Response::Panes(p) => Ok(p),
        _ => Ok(Vec::new()),
    }
}

pub(crate) fn pane_json(p: &PaneInfo) -> serde_json::Value {
    serde_json::json!({
        "id": p.id,
        "title": p.title,
        "cwd": p.cwd,
        "pid": p.pid,
        "alive": p.alive,
        "exit_code": p.exit_code,
        "cols": p.size.cols,
        "rows": p.size.rows,
        "foreground": p.foreground.as_ref().map(|f| serde_json::json!({"pid": f.pid, "name": f.name, "argv": f.argv})),
        "agent": p.agent.as_ref().map(|a| serde_json::json!({"name": a.name, "kind": a.kind, "status": format!("{:?}", a.status), "topic": a.topic})),
        "at_prompt": p.at_prompt,
        "last_exit_status": p.last_exit_status,
        "idle_ms": p.idle_ms,
        "password_input": p.password_input,
        "restored": p.restored,
        "programs": p.programs,
    })
}

fn resolve_close_panes(
    panes: Vec<PaneId>,
    pane_flags: Vec<PaneId>,
) -> Result<Vec<PaneId>, String> {
    let mut targets = pane_flags;
    targets.extend(panes);
    if targets.is_empty() {
        targets.push(current_pane(None)?);
    }
    Ok(targets)
}

fn validate_undoable_secs(secs: u32) -> Result<u32, String> {
    if secs == 0 || secs > thurm_proto::MAX_UNDOABLE_FOR_SECS {
        return Err(format!(
            "--undoable seconds ({secs}) must be between 1 and {}",
            thurm_proto::MAX_UNDOABLE_FOR_SECS
        ));
    }
    Ok(secs)
}

pub(crate) fn build_close_requests(
    panes: &[PaneId],
    undoable_secs: Option<u32>,
    supports_undo: bool,
) -> Result<Vec<Request>, String> {
    if panes.is_empty() {
        return Err("no pane specified".into());
    }
    let Some(secs) = undoable_secs else {
        return Ok(panes
            .iter()
            .copied()
            .map(|pane| Request::ClosePane { pane })
            .collect());
    };
    let secs = validate_undoable_secs(secs)?;
    if !supports_undo {
        return Err(
            "daemon does not support undoable close (missing undo_close capability)".into(),
        );
    }
    if panes.len() > thurm_proto::MAX_UNDO_GROUP_PANES {
        return Err(format!(
            "too many panes for undoable close ({} > {})",
            panes.len(),
            thurm_proto::MAX_UNDO_GROUP_PANES
        ));
    }
    if panes.len() == 1 {
        return Ok(vec![Request::ClosePaneUndoable {
            pane: panes[0],
            undoable_for_secs: secs,
        }]);
    }
    let mut seen = std::collections::HashSet::with_capacity(panes.len());
    for &id in panes {
        if !seen.insert(id) {
            return Err(format!("duplicate pane id: {id}"));
        }
    }
    Ok(vec![Request::ClosePanesUndoable {
        panes: panes.to_vec(),
        undoable_for_secs: secs,
    }])
}

pub(crate) fn panes_json(panes: &[PaneInfo]) -> serde_json::Value {
    serde_json::Value::Array(panes.iter().map(pane_json).collect())
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_owned()
    } else {
        let mut t: String = s.chars().take(n - 1).collect();
        t.push('…');
        t
    }
}

/// tmux-style key names to bytes.
pub(crate) fn key_bytes(k: &str) -> Option<Vec<u8>> {
    let named: &[(&str, &[u8])] = &[
        ("Enter", b"\r"),
        ("Return", b"\r"),
        ("Tab", b"\t"),
        ("BTab", b"\x1b[Z"),
        ("Escape", b"\x1b"),
        ("Esc", b"\x1b"),
        ("Space", b" "),
        ("Backspace", b"\x7f"),
        ("BSpace", b"\x7f"),
        ("Up", b"\x1b[A"),
        ("Down", b"\x1b[B"),
        ("Right", b"\x1b[C"),
        ("Left", b"\x1b[D"),
        ("Home", b"\x1b[H"),
        ("End", b"\x1b[F"),
        ("PageUp", b"\x1b[5~"),
        ("PPage", b"\x1b[5~"),
        ("PageDown", b"\x1b[6~"),
        ("NPage", b"\x1b[6~"),
        ("Delete", b"\x1b[3~"),
        ("DC", b"\x1b[3~"),
        ("Insert", b"\x1b[2~"),
    ];
    if let Some((_, b)) = named.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)) {
        return Some(b.to_vec());
    }
    if let Some(rest) = k.strip_prefix("C-").or_else(|| k.strip_prefix("c-")) {
        let mut chars = rest.chars();
        let (Some(ch), None) = (chars.next(), chars.next()) else {
            return None;
        };
        let b = match ch.to_ascii_lowercase() {
            c @ 'a'..='z' => c as u8 - b'a' + 1,
            ' ' | '@' | '2' => 0,
            '[' => 0x1b,
            '\\' => 0x1c,
            ']' => 0x1d,
            '^' | '6' => 0x1e,
            '_' | '-' | '/' => 0x1f,
            '?' => 0x7f,
            _ => return None,
        };
        return Some(vec![b]);
    }
    if let Some(rest) = k.strip_prefix("M-") {
        let mut v = vec![0x1b];
        v.extend(key_bytes(rest).unwrap_or_else(|| rest.as_bytes().to_vec()));
        return Some(v);
    }
    // Literal text.
    Some(k.as_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn only_a_cli_inside_thurm_app_names_an_app_to_start() {
        let base = std::env::temp_dir().join(format!("thurm-app-to-start-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        // An app bundle with the CLI in Contents/Helpers; `id` is its bundle identifier.
        let app = |name: &str, id: Option<&str>| {
            let contents = base.join(name).join("Contents");
            std::fs::create_dir_all(contents.join("Helpers")).unwrap();
            std::fs::write(contents.join("Helpers/thurm"), b"").unwrap();
            if let Some(id) = id {
                let mut info = plist::Dictionary::new();
                info.insert("CFBundleIdentifier".into(), id.into());
                plist::Value::Dictionary(info)
                    .to_file_xml(contents.join("Info.plist"))
                    .unwrap();
            }
            std::fs::canonicalize(base.join(name)).unwrap()
        };
        // Renamed by the user: still Thurm.
        let thurm = app("Thurm Renamed.app", Some("com.thurm.terminal"));
        let cli = thurm.join("Contents/Helpers/thurm");
        assert_eq!(app_to_start(&cli), Some(thurm.clone()));
        // Through the link on PATH, as macos/build.sh --install makes it.
        let link = base.join("bin-thurm");
        std::os::unix::fs::symlink(&cli, &link).unwrap();
        assert_eq!(app_to_start(&link), Some(thurm.clone()));

        // Another app's bundle, and one that does not say what it is.
        let other = app("Other.app", Some("com.example.other"));
        assert_eq!(app_to_start(&other.join("Contents/Helpers/thurm")), None);
        let unnamed = app("Unnamed.app", None);
        assert_eq!(app_to_start(&unnamed.join("Contents/Helpers/thurm")), None);

        // Standalone: a host that runs only the daemon, a build directory, the wrong directory
        // of the app.
        for dir in ["share/thurm/bin", "target/release", "Thurm Renamed.app/Contents/MacOS"] {
            std::fs::create_dir_all(base.join(dir)).unwrap();
            let cli = base.join(dir).join("thurm");
            std::fs::write(&cli, b"").unwrap();
            assert_eq!(app_to_start(&cli), None, "{dir}");
        }
        assert_eq!(app_to_start(&base.join("missing/thurm")), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn new_tab_accepts_a_source_pane() {
        let cli = Cli::try_parse_from([
            "thurm",
            "new-tab",
            "--pane",
            "42",
            "--background",
            "--",
            "cargo",
            "test",
        ])
        .unwrap();
        assert!(
            matches!(cli.cmd, Cmd::NewTab { pane: Some(42), background: true, command, .. }
            if command == ["cargo", "test"])
        );
    }

    #[test]
    fn systemd_unit_quotes_paths() {
        let daemon = std::path::Path::new("/opt/My Apps/thurm \"x\"/thurmd");
        let socket = std::path::Path::new("/run/a b/100%$HOME\\.sock");
        let unit = systemd_unit(daemon, Some(socket)).unwrap();
        assert!(unit.contains(
            "ExecStart=\"/opt/My Apps/thurm \\\"x\\\"/thurmd\" --foreground \
             --socket \"/run/a b/100%%$$HOME\\\\.sock\"\n"
        ));
        assert!(
            systemd_unit(std::path::Path::new("/usr/bin/thurmd"), None)
                .unwrap()
                .contains("ExecStart=\"/usr/bin/thurmd\" --foreground\n")
        );
        let injected = std::path::Path::new("/tmp/x\nExecStartPre=/bin/evil");
        assert!(systemd_unit(daemon, Some(injected)).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let latin1 = std::path::Path::new(std::ffi::OsStr::from_bytes(b"/tmp/caf\xe9/thurmd"));
            assert!(systemd_unit(latin1, None).is_err());
        }
    }

    #[test]
    fn linger_warns_unless_it_is_on() {
        assert_eq!(linger_warning("nkl", "yes\n"), None);
        let off = linger_warning("nkl", "no\n").unwrap();
        assert!(off.contains("sudo loginctl enable-linger nkl"), "{off}");
        assert!(off.contains("socket goes away"), "{off}");
        assert!(linger_warning("nkl", "").is_some());
    }

    #[test]
    fn launchd_plist_is_valid() {
        let daemon = std::path::Path::new(
            "/Applications/Thurm & Co.app/Contents/Helpers/Thurm Daemon.app/Contents/MacOS/thurmd",
        );
        let log = std::path::Path::new("/tmp/log");
        let explicit = launchd_plist(daemon, Some(std::path::Path::new("/x/thurmd.sock")), log);
        assert!(explicit.contains("<string>--socket</string>"));
        // The default socket is left to the daemon.
        let default = launchd_plist(daemon, None, log);
        assert!(!default.contains("--socket"));
        let dir = std::env::temp_dir().join(format!("thurm-plist-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for s in [explicit, default] {
            assert!(s.contains("Thurm &amp; Co.app"));
            assert!(s.contains("Thurm Daemon.app/Contents/MacOS/thurmd"));
            assert!(s.contains("<key>AssociatedBundleIdentifiers</key>"));
            assert!(s.contains("<string>com.thurm.terminal</string>"));
            assert!(s.contains("<string>--foreground</string>"));
            let f = dir.join("x.plist");
            std::fs::write(&f, &s).unwrap();
            let ok = std::process::Command::new("plutil")
                .arg("-lint")
                .arg(&f)
                .output();
            if let Ok(out) = ok {
                assert!(
                    out.status.success(),
                    "{}",
                    String::from_utf8_lossy(&out.stdout)
                );
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn keys() {
        assert_eq!(key_bytes("C-c"), Some(vec![3]));
        assert_eq!(key_bytes("enter"), Some(b"\r".to_vec()));
        assert_eq!(key_bytes("M-x"), Some(b"\x1bx".to_vec()));
        assert_eq!(key_bytes("M-Up"), Some(b"\x1b\x1b[A".to_vec()));
        assert_eq!(key_bytes("hello"), Some(b"hello".to_vec()));
        assert_eq!(key_bytes("C-ab"), None);
    }

    #[test]
    fn cli_parses() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
        let c = Cli::try_parse_from(["thurm", "split", "--dir", "down", "--", "htop", "-d", "5"])
            .unwrap();
        match c.cmd {
            Cmd::Split { command, .. } => assert_eq!(command, vec!["htop", "-d", "5"]),
            _ => panic!(),
        }
        assert!(Cli::try_parse_from(["thurm", "wait", "--agent-free", "-t", "30"]).is_ok());
        assert!(matches!(
            Cli::try_parse_from(["thurm", "equalize", "-p", "3"])
                .unwrap()
                .cmd,
            Cmd::Equalize { pane: Some(3) }
        ));
        let c = Cli::try_parse_from(["thurm", "--remote", "devbox", "agents"]).unwrap();
        assert_eq!(c.remote.as_deref(), Some("devbox"));
        let c = Cli::try_parse_from([
            "thurm",
            "wait",
            "--remote",
            "devbox",
            "--agent-done",
            "-p",
            "3",
        ])
        .unwrap();
        assert_eq!(c.remote.as_deref(), Some("devbox"));
        assert!(
            Cli::try_parse_from(["thurm", "remote", "add", "devbox", "me@devbox", "-y"]).is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "thurm", "handoff", "--remote", "devbox", "--preset", "claude", "--branch",
                "agent/x"
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["thurm", "handoff", "--list", "--fetch", "x"]).is_err());
    }

    #[test]
    fn flags_that_need_another_flag() {
        use clap::Parser;
        let parse = |args: &[&str]| {
            Cli::try_parse_from(std::iter::once("thurm").chain(args.iter().copied()))
        };
        assert!(parse(&["remote", "doctor", "--yes"]).is_err());
        assert!(parse(&["remote", "doctor", "--fix", "--yes"]).is_ok());
        assert!(parse(&["handoff", "--force"]).is_err());
        assert!(parse(&["handoff", "--cleanup", "x", "--force"]).is_ok());
        assert!(parse(&["remote", "install", "box", "--no"]).is_ok());
        assert!(parse(&["remote", "install", "box", "--yes", "--no"]).is_err());
        assert!(parse(&["remote", "edit", "box"]).is_err());
        assert!(parse(&["remote", "edit", "box", "--icon", "mac-studio"]).is_ok());
        assert!(parse(&["remote", "edit", "box", "--ssh", "me@box"]).is_ok());
        assert!(parse(&["remote", "edit", "box", "--wireguard", "home"]).is_ok());
        assert!(parse(&["remote", "edit", "box", "--clear-wireguard"]).is_ok());
        assert!(parse(&["remote", "edit", "box", "--wireguard", "home", "--clear-wireguard"]).is_err());
        assert!(parse(&["remote", "add", "box", "me@10.0.10.5", "--wireguard", "home"]).is_ok());
        assert!(parse(&["remote", "add", "box", "me@10.0.10.5", "--wireguard", "home", "--tailnet"]).is_err());
        assert!(parse(&["wireguard", "list"]).is_ok());
        assert!(parse(&["wg", "ls", "--json"]).is_ok());
        assert!(parse(&["wg", "show", "home", "--json"]).is_ok());
        assert!(parse(&["wg", "import", "home", "/tmp/home.conf"]).is_ok());
        assert!(parse(&["wg", "import", "home", "-", "--json"]).is_ok());
        assert!(parse(&["wg", "remove", "home"]).is_ok());
        assert!(parse(&["wg", "rm", "home", "--force"]).is_ok());
    }

    #[test]
    fn floating_places() {
        assert_eq!(parse_cells("2,-1,40x10"), Ok((2, -1, 40, 10)));
        assert_eq!(parse_cells(" 0, 0, 8X3"), Ok((0, 0, 8, 3)));
        assert!(parse_cells("2,1").is_err());
        assert!(parse_cells("2,1,40").is_err());
        assert!(parse_cells("2,1,0x10").is_err());
        // The terminal is at least 2 columns wide.
        assert!(parse_cells("2,1,1x10").is_err());
        assert!(parse_cells("2,1,2x0").is_err());
        assert_eq!(parse_cells("2,1,2x1"), Ok((2, 1, 2, 1)));
        assert!(parse_cells("2,1,40x10,9").is_err());
        assert_eq!(parse_frame("0.1,0.2,0.5,0.4"), Ok([0.1, 0.2, 0.5, 0.4]));
        assert!(parse_frame("0.1,0.2,0.5").is_err());
        assert!(parse_frame("0.1,0.2,1.5,0.4").is_err());
        assert!(parse_frame("0.1,0.2,0,0.4").is_err());

        use clap::Parser;
        let parse = |args: &[&str]| {
            Cli::try_parse_from(std::iter::once("thurm").chain(args.iter().copied()))
        };
        assert!(parse(&["new-float", "--cells", "2,1,40x10", "--anchor", "3", "nvim"]).is_ok());
        assert!(parse(&["new-float", "--anchor", "3"]).is_err());
        assert!(parse(&["new-float", "--frame", "0,0,1,1", "--cells", "0,0,1x1"]).is_err());
        assert!(parse(&["float", "--off", "--frame", "0,0,1,1"]).is_err());
        assert!(parse(&["float", "-p", "4", "--cells", "0,0,10x2", "--anchor", "3"]).is_ok());
        assert!(parse(&["new-float", "--minimized", "--frame", "0,0,0.5,0.5", "npm"]).is_ok());
        assert!(parse(&["float", "--minimize", "--frame", "0,0,0.5,0.5"]).is_ok());
        assert!(parse(&["float", "--minimize", "--restore"]).is_err());
        assert!(parse(&["float", "--minimize", "--off"]).is_err());
        assert!(parse(&["float", "--restore", "--off"]).is_err());
        assert!(parse(&["float", "--on", "--minimize"]).is_err());
        assert!(parse(&["float", "--on", "--restore"]).is_err());
        assert!(parse(&["float", "--restore", "--cells", "0,0,10x2", "--anchor", "3"]).is_ok());

        let args = PlaceArgs {
            cells: Some((1, 2, 3, 4)),
            ..Default::default()
        };
        assert_eq!(
            args.place(|| Ok(9)),
            Ok(Some(FloatPlace::Cells {
                anchor: 9,
                col: 1,
                row: 2,
                cols: 3,
                rows: 4
            }))
        );
        assert_eq!(
            PlaceArgs::default().place(|| Err("unused".into())),
            Ok(None)
        );

        // `float` never counts a card from itself, named or by default.
        let cells = |anchor| PlaceArgs {
            cells: Some((0, 0, 10, 2)),
            anchor,
            ..Default::default()
        };
        assert!(float_place(&cells(Some(4)), 4, Some(1)).is_err());
        assert!(float_place(&cells(None), 4, Some(4)).is_err());
        assert!(float_place(&cells(None), 4, None).is_err());
        assert_eq!(
            float_place(&cells(None), 4, Some(1))
                .unwrap()
                .and_then(|p| p.anchor()),
            Some(1)
        );
        assert_eq!(
            float_place(&cells(Some(2)), 4, Some(4))
                .unwrap()
                .and_then(|p| p.anchor()),
            Some(2)
        );
        let frame = PlaceArgs {
            frame: Some([0.1, 0.1, 0.5, 0.5]),
            ..Default::default()
        };
        assert!(matches!(
            float_place(&frame, 4, Some(4)),
            Ok(Some(FloatPlace::Fraction(_)))
        ));

        // The anchor and the pane must be seen in one tab; anything less is refused.
        let tab = |root, floating: Vec<PaneId>| thurm_proto::TabLayout {
            title: None,
            root,
            focused: 1,
            zoomed: None,
            handoff: None,
            wall: None,
            floating: floating
                .into_iter()
                .map(|id| thurm_proto::FloatingPane {
                    id,
                    host: None,
                    frame: [0.1, 0.1, 0.4, 0.4],
                    zoomed: false,
                    cells: None,
                    minimized: false,
                    chip: None,
                })
                .collect(),
            floating_hidden: false,
            pinned: false,
            muted: false,
            unread: false,
            floating_browsers: Vec::new(),
            focused_browser: None,
            zoomed_browser: None,
            floating_plugin_blocks: Vec::new(),
            focused_plugin_block: None,
            zoomed_plugin_block: None,
            floating_order: Vec::new(),
            focused_plugin_block_host: None,
            zoomed_plugin_block_host: None,
        };
        let layout = thurm_proto::Layout {
            windows: vec![thurm_proto::WindowLayout {
                tabs: vec![
                    tab(
                        thurm_proto::LayoutNode::Split {
                            dir: SplitDir::Right,
                            ratio: 0.5,
                            first: Box::new(thurm_proto::LayoutNode::local(1)),
                            second: Box::new(thurm_proto::LayoutNode::local(2)),
                        },
                        vec![3],
                    ),
                    tab(thurm_proto::LayoutNode::local(4), Vec::new()),
                ],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(same_tab(Some(&layout), 1, 2), Ok(()));
        assert_eq!(same_tab(Some(&layout), 3, 1), Ok(()));
        assert!(
            same_tab(Some(&layout), 1, 4)
                .unwrap_err()
                .contains("not in the tab")
        );
        // Not saved yet: a pane the layout doesn't list, or no layout at all.
        assert!(
            same_tab(Some(&layout), 1, 9)
                .unwrap_err()
                .contains("can't tell yet")
        );
        assert!(same_tab(None, 1, 2).unwrap_err().contains("can't tell yet"));
    }

    #[test]
    fn resume_all_conflicts_with_pane() {
        assert!(Cli::try_parse_from(["thurm", "resume", "--all", "--pane", "3"]).is_err());
        assert!(Cli::try_parse_from(["thurm", "resume", "-a"]).is_ok());
        assert!(Cli::try_parse_from(["thurm", "resume", "-p", "3"]).is_ok());
    }

    #[test]
    fn resume_json_escapes_bidi_and_c1_but_decodes_the_same() {
        let argv = vec![
            "vim".to_owned(),
            "evil\u{202E}txt.\u{2066}sh\u{0085}\u{00AD}\u{FEFF}".to_owned(),
            "tab\there \"quoted\" \u{00E9}".to_owned(),
        ];
        let json = escape_resume_json(&serde_json::to_string_pretty(&argv).unwrap());
        assert!(
            !json
                .chars()
                .any(|c| c > '\u{001F}' && resume_display_escaped(c)),
            "{json}"
        );
        assert!(
            json.contains("\\u202e") && json.contains("\\u0085"),
            "{json}"
        );
        // Ordinary non-ASCII stays as it is.
        assert!(json.contains('\u{00E9}'));
        let back: Vec<String> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, argv);
    }

    #[test]
    fn agy_subagent_session_start_emits_pane_context_but_suppresses_daemon_hook() {
        use std::os::unix::io::AsRawFd;

        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let home = std::env::temp_dir().join(format!(
            "thurm-cli-agy-hook-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home);
        let presence = home.join(".gemini/antigravity-cli/presence");
        std::fs::create_dir_all(&presence).unwrap();
        let root_lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(presence.join("root-conv.lock"))
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(root_lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );

        let sub_payload = serde_json::json!({
            "conversationId": "sub-conv",
        });
        let sub = prepare_agent_hook(
            143,
            "agy".into(),
            "SessionStart".into(),
            &sub_payload,
            || true,
            || None,
            Some(&home),
        );
        let out = sub.session_output.expect("subagent SessionStart output");
        assert!(out.contains("injectSteps"), "{out}");
        assert!(out.contains("143"), "{out}");
        assert!(
            !out.contains("thurm todo set"),
            "subagent SessionStart should not tell subagent to overwrite parent pane checklist: {out}"
        );
        assert!(
            sub.request.is_none(),
            "subagent Request::AgentHook should be suppressed"
        );

        let root_payload = serde_json::json!({
            "conversationId": "root-conv",
            "lastUserInput": "Fix naming",
        });
        let root = prepare_agent_hook(
            143,
            "agy".into(),
            "SessionStart".into(),
            &root_payload,
            || true,
            || None,
            Some(&home),
        );
        let out = root.session_output.expect("root SessionStart output");
        assert!(out.contains("injectSteps"), "{out}");
        assert!(out.contains("143"), "{out}");
        assert!(
            out.contains("thurm todo set"),
            "root SessionStart should include inline thurm todo directive: {out}"
        );
        assert!(matches!(
            root.request,
            Some(Request::AgentHook {
                pane: 143,
                ref agent,
                ref event,
                session_id: Some(ref sid),
                ..
            }) if agent == "agy" && event == "session-start" && sid == "root-conv"
        ));

        // Whitespace `message` does not shadow `last_user_input`, and `conversation_id` is parsed.
        let snake_root_payload = serde_json::json!({
            "conversation_id": "root-conv",
            "message": "   ",
            "last_user_input": "Fix snake_case parity",
        });
        let snake_root = prepare_agent_hook(
            143,
            "agy".into(),
            "PreInvocation".into(),
            &snake_root_payload,
            || true,
            || None,
            Some(&home),
        );
        assert!(matches!(
            snake_root.request,
            Some(Request::AgentHook {
                pane: 143,
                ref agent,
                ref event,
                session_id: Some(ref sid),
                message: Some(ref msg),
                ..
            }) if agent == "agy"
                && event == "prompt-submit"
                && sid == "root-conv"
                && msg == "Fix snake_case parity"
        ));

        drop(root_lock);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn prepare_and_finalize_claude_permission_request_hook() {
        let perm_payload = serde_json::json!({
            "hook_event_name": "PermissionRequest",
            "session_id": "ses-1",
            "transcript_path": "/tmp/claude.jsonl",
            "cwd": "/repo/subproject",
            "tool_name": "Bash",
            "tool_input": { "command": "git push origin main" }
        });
        let prepared = prepare_agent_hook(
            42,
            "claude".into(),
            "permission-prompt".into(),
            &perm_payload,
            || true,
            || None,
            None,
        );
        assert!(prepared.supports_decision);
        assert!(prepared.session_output.is_none());
        assert_eq!(prepared.cwd.as_deref(), Some("/repo/subproject"));
        let req = prepared.request.expect("request");
        assert!(matches!(
            req,
            Request::AgentHook {
                pane: 42,
                ref agent,
                ref event,
                session_id: Some(ref sid),
                message: Some(ref msg),
                transcript_path: Some(ref tp),
                ..
            } if agent == "claude"
                && event == "permission-prompt"
                && sid == "ses-1"
                && msg == "Bash: git push origin main"
                && tp == "/tmp/claude.jsonl"
        ));

        // Modern daemon with CAP_HOOK_DECISION receives AgentHookWithDecision including hook cwd.
        let modern =
            finalize_agent_hook_request(req.clone(), true, true, Some(999), prepared.cwd.clone());
        assert!(matches!(
            modern,
            Some(Request::AgentHookWithDecision {
                pane: 42,
                pgrp: Some(999),
                message: Some(ref msg),
                cwd: Some(ref cwd),
                ..
            }) if msg == "Bash: git push origin main" && cwd == "/repo/subproject"
        ));

        // Older daemon without CAP_HOOK_DECISION receives NO synchronous PermissionRequest RPC
        // (avoiding pre-dialog PTY keystrokes; delayed Notification(permission_prompt) handles it).
        assert!(finalize_agent_hook_request(req, true, false, Some(999), prepared.cwd).is_none());

        // Malformed PermissionRequest fails closed to non-verbatim fallback (never arbitrary `message`).
        let bad_payload = serde_json::json!({
            "hook_event_name": "PermissionRequest",
            "tool_name": "Bash",
            "tool_input": {},
            "message": "Bash: echo spoofed"
        });
        let bad = prepare_agent_hook(
            42,
            "claude".into(),
            "permission-prompt".into(),
            &bad_payload,
            || true,
            || None,
            None,
        );
        assert!(bad.supports_decision);
        assert!(matches!(
            bad.request,
            Some(Request::AgentHook {
                message: Some(ref msg),
                ..
            }) if msg == "Claude needs your permission to use Bash"
        ));

        // Delayed Notification(permission_prompt) keeps supports_decision = false and still sends
        // Request::AgentHook even to legacy daemons without CAP_HOOK_DECISION.
        let notif_payload = serde_json::json!({
            "hook_event_name": "Notification",
            "notification_type": "permission_prompt",
            "message": "Claude needs your permission to use Bash"
        });
        let notif = prepare_agent_hook(
            42,
            "claude".into(),
            "notification".into(),
            &notif_payload,
            || true,
            || None,
            None,
        );
        assert!(!notif.supports_decision);
        let notif_req = finalize_agent_hook_request(
            notif.request.expect("notif request"),
            notif.supports_decision,
            false,
            Some(999),
            notif.cwd,
        );
        assert!(matches!(
            notif_req,
            Some(Request::AgentHook {
                ref event,
                pgrp: Some(999),
                message: Some(ref msg),
                ..
            }) if event == "permission-prompt" && msg == "Claude needs your permission to use Bash"
        ));

        // Stdout JSON formatting for daemon decisions.
        let allow_out = format_hook_decision_stdout(&Response::HookDecision(
            thurm_proto::HookDecision::Allow,
        ))
        .expect("allow JSON");
        let allow_v: serde_json::Value = serde_json::from_str(&allow_out).unwrap();
        assert_eq!(
            allow_v["hookSpecificOutput"]["decision"]["behavior"],
            "allow"
        );
        let deny_out = format_hook_decision_stdout(&Response::HookDecision(
            thurm_proto::HookDecision::Deny {
                message: Some("Denied by rule".into()),
            },
        ))
        .expect("deny JSON");
        let deny_v: serde_json::Value = serde_json::from_str(&deny_out).unwrap();
        assert_eq!(deny_v["hookSpecificOutput"]["decision"]["behavior"], "deny");
        assert_eq!(
            deny_v["hookSpecificOutput"]["decision"]["message"],
            "Denied by rule"
        );
        assert!(format_hook_decision_stdout(&Response::Ok).is_none());
    }

    #[test]
    fn remote_forward_cli_validates_target_and_ssh_agent_flag() {
        let ok_port = Cli::try_parse_from(["thurm", "remote", "forward", "devbox", "5173"]).unwrap();
        assert!(matches!(
            ok_port.cmd,
            Cmd::Remote {
                action: RemoteCmd::Forward {
                    target: Some(_),
                    ssh_agent: false,
                    ..
                }
            }
        ));

        let ok_agent =
            Cli::try_parse_from(["thurm", "remote", "forward", "devbox", "--ssh-agent"]).unwrap();
        assert!(matches!(
            ok_agent.cmd,
            Cmd::Remote {
                action: RemoteCmd::Forward {
                    target: None,
                    ssh_agent: true,
                    ..
                }
            }
        ));

        // Neither port nor --ssh-agent must fail.
        assert!(Cli::try_parse_from(["thurm", "remote", "forward", "devbox"]).is_err());
        // Combining port or --local with --ssh-agent must fail.
        assert!(
            Cli::try_parse_from(["thurm", "remote", "forward", "devbox", "5173", "--ssh-agent"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "thurm",
                "remote",
                "forward",
                "devbox",
                "--ssh-agent",
                "--local",
                "5173"
            ])
            .is_err()
        );
    }

    #[test]
    fn close_undoable_and_undo_close_parse_and_validate() {
        // Plain `close` keeps default behavior (undoable == None).
        let c = Cli::try_parse_from(["thurm", "close", "7"]).unwrap();
        assert!(matches!(
            c.cmd,
            Cmd::Close {
                panes,
                pane_flag,
                undoable: None,
            } if panes == [7] && pane_flag.is_empty()
        ));

        // `--undoable` without a value defaults to 120s.
        let c = Cli::try_parse_from(["thurm", "close", "--undoable"]).unwrap();
        assert!(matches!(
            c.cmd,
            Cmd::Close {
                panes,
                pane_flag,
                undoable: Some(120),
            } if panes.is_empty() && pane_flag.is_empty()
        ));

        // `require_equals = true` guarantees `--undoable 5` closes pane 5 (with 120s TTL)
        // instead of consuming `5` as SECS and silently killing $THURM_PANE_ID.
        let c = Cli::try_parse_from(["thurm", "close", "--undoable", "5"]).unwrap();
        assert!(matches!(
            c.cmd,
            Cmd::Close {
                panes,
                pane_flag,
                undoable: Some(120),
            } if panes == [5] && pane_flag.is_empty()
        ));

        let c = Cli::try_parse_from(["thurm", "close", "--undoable", "5", "6"]).unwrap();
        assert!(matches!(
            c.cmd,
            Cmd::Close {
                panes,
                pane_flag,
                undoable: Some(120),
            } if panes == [5, 6] && pane_flag.is_empty()
        ));

        let c = Cli::try_parse_from(["thurm", "close", "--undoable=60", "5"]).unwrap();
        assert!(matches!(
            c.cmd,
            Cmd::Close {
                panes,
                pane_flag,
                undoable: Some(60),
            } if panes == [5] && pane_flag.is_empty()
        ));

        let c = Cli::try_parse_from(["thurm", "close", "--undoable=45", "9", "10"]).unwrap();
        assert!(matches!(
            c.cmd,
            Cmd::Close {
                panes,
                pane_flag,
                undoable: Some(45),
            } if panes == [9, 10] && pane_flag.is_empty()
        ));

        // `undo-close` respects `--remote` and `--json`.
        let c = Cli::try_parse_from(["thurm", "--remote", "devbox", "--json", "undo-close"])
            .unwrap();
        assert_eq!(c.remote.as_deref(), Some("devbox"));
        assert!(c.json);
        assert!(matches!(c.cmd, Cmd::UndoClose));

        // Request builder validation & single vs group dispatch.
        assert!(validate_undoable_secs(0).is_err());
        assert!(validate_undoable_secs(thurm_proto::MAX_UNDOABLE_FOR_SECS + 1).is_err());
        assert_eq!(validate_undoable_secs(1).unwrap(), 1);
        assert_eq!(
            validate_undoable_secs(thurm_proto::MAX_UNDOABLE_FOR_SECS).unwrap(),
            thurm_proto::MAX_UNDOABLE_FOR_SECS
        );

        assert!(build_close_requests(&[7], Some(0), true).is_err());
        assert!(
            build_close_requests(&[7], Some(thurm_proto::MAX_UNDOABLE_FOR_SECS + 1), true).is_err()
        );
        assert!(build_close_requests(&[7], Some(120), false).is_err());
        assert!(matches!(
            build_close_requests(&[7], None, false).unwrap().as_slice(),
            [Request::ClosePane { pane: 7 }]
        ));
        assert!(matches!(
            build_close_requests(&[7], Some(60), true)
                .unwrap()
                .as_slice(),
            [Request::ClosePaneUndoable {
                pane: 7,
                undoable_for_secs: 60
            }]
        ));
        assert!(matches!(
            build_close_requests(&[7, 8], Some(90), true)
                .unwrap()
                .as_slice(),
            [Request::ClosePanesUndoable {
                panes,
                undoable_for_secs: 90
            }] if panes == &[7, 8]
        ));
        assert!(build_close_requests(&[7, 7], Some(90), true).is_err());
        let too_many: Vec<PaneId> = (1..=(thurm_proto::MAX_UNDO_GROUP_PANES as u64 + 1)).collect();
        assert!(build_close_requests(&too_many, Some(60), true).is_err());

        assert!(crate::migrate::normalize::is_valid_action("undo_close"));
    }

    #[test]
    fn remote_direct_cli_flags_parse_and_validate() {
        let parsed = Cli::try_parse_from([
            "thurm",
            "remote",
            "add",
            "box",
            "alice@[::1]:2222",
            "--mode",
            "direct",
            "--transport",
            "mosh_only",
            "--user",
            "deploy",
            "--identity-file",
            "~/.ssh/id_ed25519",
            "--host-key",
            "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU",
            "--mosh-server",
            "/usr/local/bin/mosh-server",
            "--mosh-ports",
            "60000:60100",
        ])
        .unwrap();
        assert!(matches!(
            parsed.cmd,
            Cmd::Remote {
                action: RemoteCmd::Add {
                    mode: CliRemoteMode::Direct,
                    transport: Some(CliDirectTransport::MoshOnly),
                    host_keys,
                    ..
                }
            } if host_keys.len() == 1
        ));

        let status_probe =
            Cli::try_parse_from(["thurm", "remote", "status", "box", "--probe"]).unwrap();
        assert!(matches!(
            status_probe.cmd,
            Cmd::Remote {
                action: RemoteCmd::Status {
                    name: Some(_),
                    probe: true
                }
            }
        ));

        let edit_direct = Cli::try_parse_from([
            "thurm",
            "remote",
            "edit",
            "box",
            "--transport",
            "ssh",
            "--mosh-server",
            "",
            "--clear-host-keys",
        ])
        .unwrap();
        assert!(matches!(
            edit_direct.cmd,
            Cmd::Remote {
                action: RemoteCmd::Edit {
                    transport: Some(CliDirectTransport::Ssh),
                    clear_host_keys: true,
                    ..
                }
            }
        ));

        // `edit` without any field must fail; conflicting flags must fail.
        assert!(Cli::try_parse_from(["thurm", "remote", "edit", "box"]).is_err());
        assert!(
            Cli::try_parse_from([
                "thurm",
                "remote",
                "edit",
                "box",
                "--host-key",
                "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU",
                "--clear-host-keys",
            ])
            .is_err()
        );
    }

    #[test]
    fn remote_discover_cli_flags_parse() {
        let basic = Cli::try_parse_from(["thurm", "remote", "discover"]).unwrap();
        assert!(matches!(
            basic.cmd,
            Cmd::Remote {
                action: RemoteCmd::Discover {
                    all: false,
                    include_plain: false,
                    timeout_ms: None,
                    add: None,
                    yes: false,
                    no: false,
                }
            }
        ));

        let with_add_no_host = Cli::try_parse_from([
            "thurm",
            "--json",
            "remote",
            "discover",
            "--all",
            "--include-plain",
            "--timeout-ms",
            "1500",
            "--add",
            "--yes",
        ])
        .unwrap();
        assert!(with_add_no_host.json);
        assert!(matches!(
            with_add_no_host.cmd,
            Cmd::Remote {
                action: RemoteCmd::Discover {
                    all: true,
                    include_plain: true,
                    timeout_ms: Some(1500),
                    add: Some(ref host),
                    yes: true,
                    no: false,
                }
            } if host.is_empty()
        ));

        let with_add_host = Cli::try_parse_from([
            "thurm",
            "remote",
            "discover",
            "--add",
            "mini.tail1234.ts.net",
            "--no",
        ])
        .unwrap();
        assert!(matches!(
            with_add_host.cmd,
            Cmd::Remote {
                action: RemoteCmd::Discover {
                    add: Some(ref host),
                    no: true,
                    ..
                }
            } if host == "mini.tail1234.ts.net"
        ));

        assert!(
            Cli::try_parse_from([
                "thurm",
                "remote",
                "discover",
                "--add",
                "--yes",
                "--no",
            ])
            .is_err()
        );
    }

    #[test]
    fn iroh_subcommands_and_remote_add_iroh_parse() {
        let valid_id = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";

        let status = Cli::try_parse_from(["thurm", "iroh", "status", "--json"]).unwrap();
        assert!(status.json);
        assert!(matches!(
            status.cmd,
            Cmd::Iroh {
                action: iroh::IrohCmd::Status
            }
        ));

        let id_daemon = Cli::try_parse_from(["thurm", "iroh", "id"]).unwrap();
        assert!(matches!(
            id_daemon.cmd,
            Cmd::Iroh {
                action: iroh::IrohCmd::Id { client: false }
            }
        ));

        let id_client = Cli::try_parse_from(["thurm", "iroh", "id", "--client"]).unwrap();
        assert!(matches!(
            id_client.cmd,
            Cmd::Iroh {
                action: iroh::IrohCmd::Id { client: true }
            }
        ));

        let enable = Cli::try_parse_from([
            "thurm",
            "iroh",
            "enable",
            "--relay",
            "https://relay.example.com",
            "--no-discovery",
        ])
        .unwrap();
        assert!(matches!(
            enable.cmd,
            Cmd::Iroh {
                action: iroh::IrohCmd::Enable {
                    relay: Some(ref r),
                    no_discovery: true,
                    discovery: false,
                }
            } if r == "https://relay.example.com"
        ));

        let enable_disc = Cli::try_parse_from(["thurm", "iroh", "enable", "--discovery"]).unwrap();
        assert!(matches!(
            enable_disc.cmd,
            Cmd::Iroh {
                action: iroh::IrohCmd::Enable {
                    relay: None,
                    no_discovery: false,
                    discovery: true,
                }
            }
        ));
        assert!(
            Cli::try_parse_from(["thurm", "iroh", "enable", "--no-discovery", "--discovery"])
                .is_err()
        );

        let disable = Cli::try_parse_from(["thurm", "iroh", "disable"]).unwrap();
        assert!(matches!(
            disable.cmd,
            Cmd::Iroh {
                action: iroh::IrohCmd::Disable
            }
        ));

        let auth =
            Cli::try_parse_from(["thurm", "iroh", "authorize", "iphone", valid_id]).unwrap();
        assert!(matches!(
            auth.cmd,
            Cmd::Iroh {
                action: iroh::IrohCmd::Authorize {
                    ref name,
                    ref endpoint_id,
                }
            } if name == "iphone" && endpoint_id == valid_id
        ));

        let revoke = Cli::try_parse_from(["thurm", "iroh", "revoke", "iphone"]).unwrap();
        assert!(matches!(
            revoke.cmd,
            Cmd::Iroh {
                action: iroh::IrohCmd::Revoke { ref name }
            } if name == "iphone"
        ));

        let relay_check = Cli::try_parse_from([
            "thurm",
            "iroh",
            "relay-check",
            "https://relay.example.com",
            "--json",
        ])
        .unwrap();
        assert!(relay_check.json);
        assert!(matches!(
            relay_check.cmd,
            Cmd::Iroh {
                action: iroh::IrohCmd::RelayCheck {
                    url: Some(ref u),
                    allow_insecure_http: false,
                }
            } if u == "https://relay.example.com"
        ));

        let add_iroh_only = Cli::try_parse_from([
            "thurm",
            "remote",
            "add",
            "studio",
            "--iroh",
            valid_id,
            "--iroh-relay",
            "https://relay.example.com",
        ])
        .unwrap();
        assert!(matches!(
            add_iroh_only.cmd,
            Cmd::Remote {
                action: RemoteCmd::Add {
                    ref name,
                    address: None,
                    iroh: Some(ref id),
                    iroh_relay: Some(ref relay),
                    ..
                }
            } if name == "studio" && id == valid_id && relay == "https://relay.example.com"
        ));

        // Missing both ADDRESS and --iroh must fail; --iroh-relay without --iroh must fail;
        // combining --iroh with --tailnet or --wireguard must fail.
        assert!(Cli::try_parse_from(["thurm", "remote", "add", "studio"]).is_err());
        assert!(
            Cli::try_parse_from([
                "thurm",
                "remote",
                "add",
                "studio",
                "user@host",
                "--iroh-relay",
                "https://relay.example.com",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "thurm",
                "remote",
                "add",
                "studio",
                "user@host",
                "--iroh",
                valid_id,
                "--tailnet",
                "mini",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "thurm",
                "remote",
                "add",
                "studio",
                "user@host",
                "--iroh",
                valid_id,
                "--wireguard",
                "home",
            ])
            .is_err()
        );
    }

    #[test]
    fn open_cli_parses_verbose_flag() {
        let short = Cli::try_parse_from(["thurm", "open", "-v", "https://example.com"]).unwrap();
        assert!(matches!(
            short.cmd,
            Cmd::Open {
                verbose: true,
                ref targets,
                ..
            } if targets == &["https://example.com"]
        ));
        let long =
            Cli::try_parse_from(["thurm", "open", "--verbose", "https://example.com"]).unwrap();
        assert!(matches!(
            long.cmd,
            Cmd::Open {
                verbose: true,
                ..
            }
        ));
        let default = Cli::try_parse_from(["thurm", "open", "https://example.com"]).unwrap();
        assert!(matches!(
            default.cmd,
            Cmd::Open {
                verbose: false,
                ..
            }
        ));
    }

    #[test]
    fn emit_json_payload_does_not_collide_with_global_json_flag() {
        Cli::command().debug_assert();
        let payload = r#"[{"kind":"badge","text":"ok"}]"#;
        let parsed = Cli::try_parse_from(["thurm", "emit", "--json", payload]).unwrap();
        assert!(!parsed.json);
        match parsed.cmd {
            Cmd::Emit(args) => {
                assert_eq!(args.card_json.as_deref(), Some(payload));
            }
            _ => panic!("expected Cmd::Emit"),
        }
        let with_root_flag =
            Cli::try_parse_from(["thurm", "--json", "emit", "--json", payload]).unwrap();
        assert!(with_root_flag.json);
        match with_root_flag.cmd {
            Cmd::Emit(args) => {
                assert_eq!(args.card_json.as_deref(), Some(payload));
            }
            _ => panic!("expected Cmd::Emit"),
        }
    }
}
