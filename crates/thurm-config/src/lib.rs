//! Thurm configuration.
//!
//! Loaded from `$XDG_CONFIG_HOME/thurm/config.toml` (falling back to `~/.config/thurm/config.toml`
//! on every platform, macOS included, like most terminals). Every field has a default, so an
//! empty or missing file is a valid configuration.

mod agents;
pub mod hooks;
#[cfg(unix)]
pub mod plugins;
mod overlay;
mod programs;
mod resume;
pub mod settings;
mod themes;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thurm_proto::AgentStatus;

pub use agents::{AgentDef, builtin_agents};
pub use programs::{CATEGORIES, ProgramDef, builtin_programs, executable_name, identify, marks};
pub use resume::{
    FlagArity, ResumeProgramsMode, ResumeRule, builtin_resume_rules, resolve_resume_rules,
    resume_rule_warnings,
};
pub use themes::{Theme, builtin_theme, builtin_theme_names, is_own_theme};

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Config {
    /// How many of the config migrations this file has had (see `MIGRATIONS`).
    pub config_version: usize,
    pub font: FontConfig,
    pub window: WindowConfig,
    pub cursor: CursorConfig,
    pub colors: ColorConfig,
    pub terminal: TerminalConfig,
    pub session: SessionConfig,
    pub security: SecurityConfig,
    pub notifications: NotificationConfig,
    pub agents: AgentsConfig,
    pub programs: ProgramsConfig,
    pub ai: AiConfig,
    pub updates: UpdatesConfig,
    pub quick_terminal: QuickTerminalConfig,
    /// Agent notifications to paired phones, through a push relay (`[push]`).
    pub push: PushConfig,
    /// Serving the daemon over Tailscale (`[tailscale]`).
    pub tailscale: TailscaleConfig,
    /// Plugins in the config directory's `plugins/` (`[plugins]`).
    pub plugins: PluginsConfig,
    /// Extra key bindings: `"cmd+shift+d" = "split_down"`.
    pub keybindings: std::collections::BTreeMap<String, String>,
    /// Commands of your own, in the command palette and on keys (`[[commands]]`).
    pub commands: Vec<CommandConfig>,
    /// Commands the daemon runs when something happens in a pane (`[[on]]`).
    pub on: Vec<EventHook>,
    /// Other machines running `thurmd`, shown as remote workspaces (`[[remote]]`).
    pub remote: Vec<RemoteConfig>,
}

/// A command of your own (`[[commands]]`): the daemon runs `exec` when it is picked in the
/// command palette or its `key` is pressed, with the focused pane in `THURM_PANE_ID`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct CommandConfig {
    /// Shown in the command palette, and how the app asks the daemon to run it.
    pub name: String,
    /// The program and its arguments, run through the login shell like a pane's command.
    pub exec: Vec<String>,
    /// A key for it, written like a `[keybindings]` chord ("cmd+shift+l"); empty for none.
    pub key: String,
}

/// What an `[[on]]` hook runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookEvent {
    /// An agent entered a state of the notification matrix.
    Agent(NoticeState),
    /// A command at the shell prompt finished (needs shell integration).
    CommandFinished,
    /// A pane's process exited.
    PaneExited,
}

impl HookEvent {
    pub const ALL: [HookEvent; 8] = [
        Self::Agent(NoticeState::Working),
        Self::Agent(NoticeState::Waiting),
        Self::Agent(NoticeState::Blocked),
        Self::Agent(NoticeState::Finished),
        Self::Agent(NoticeState::Failed),
        Self::Agent(NoticeState::Idle),
        Self::CommandFinished,
        Self::PaneExited,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Agent(NoticeState::Working) => "agent_working",
            Self::Agent(NoticeState::Waiting) => "agent_waiting",
            Self::Agent(NoticeState::Blocked) => "agent_blocked",
            Self::Agent(NoticeState::Finished) => "agent_finished",
            Self::Agent(NoticeState::Failed) => "agent_failed",
            Self::Agent(NoticeState::Idle) => "agent_idle",
            Self::CommandFinished => "command_finished",
            Self::PaneExited => "pane_exited",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.name() == name)
    }
}

/// A command the daemon runs on an event (`[[on]]`), with the event as JSON on its stdin.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct EventHook {
    /// One of [`HookEvent`]'s names, such as "agent_finished".
    pub event: String,
    /// The program and its arguments, run through the login shell like a pane's command.
    pub exec: Vec<String>,
    /// For `command_finished`: only commands that ran at least this many seconds.
    pub min_secs: u64,
}

impl EventHook {
    pub fn event(&self) -> Option<HookEvent> {
        HookEvent::parse(&self.event)
    }
}

/// A host whose `thurmd` the app attaches to over the system `ssh`, or over the tailnet.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RemoteConfig {
    /// Shown in the sidebar and used by `thurm --remote NAME`: letters, digits, `-`, `_`.
    pub name: String,
    /// ssh target: a `Host` alias, `user@host` or `ssh://user@host:port`. Empty for a host
    /// reached over the tailnet only (see [`RemoteConfig::ssh_target`]).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
    /// The remote daemon's socket; discovered with `thurm socket-path` when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// OSC 52 clipboard reads by this host's programs: ask every time, always allow, or never.
    #[serde(default)]
    pub clipboard_read: ClipboardRead,
    /// Reach the daemon over the tailnet instead of an ssh tunnel: its
    /// `wss://<node>.<tailnet>.ts.net/v1/connect`, a `ws://<address>:<port>/v1/connect` of its
    /// host listener, or a peer's name (see [`parse_remote_tailnet`]). `host` stays ssh's, for
    /// installing, the doctor and handoff, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailnet: Option<String>,
    /// The daemon's identifier as it was when the host was added, to refuse adding the same
    /// daemon under a second name. Dropped when the host's `host`, `tailnet` or `socket` is
    /// changed ([`with_remote_setting`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_id: Option<String>,
    /// Cmd-click on a `localhost` link in this host's panes opens it through a forward of that
    /// port to this Mac, instead of this Mac's own port.
    #[serde(default = "default_true")]
    pub forward_links: bool,
    /// Icon shown for this host in the sidebar and pickers: a preset (`mac-studio`, `mac-mini`,
    /// `macbook`, `imac`, `mac-pro`, `pc`, `server`, `cloud`, `cpu`, `drive`, `terminal`,
    /// `globe`), or an SF Symbol name on macOS. Unset = the default globe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

impl RemoteConfig {
    /// Its ssh target, `None` for a host reached over the tailnet only.
    pub fn ssh_target(&self) -> Option<&str> {
        Some(self.host.trim()).filter(|h| !h.is_empty())
    }
}

/// Where a `[[remote]]`'s `tailnet` points.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TailnetTarget {
    /// A daemon's WebSocket: `url` as the client opens it, `host` and `port` to dial.
    Url {
        url: String,
        tls: bool,
        host: String,
        port: u16,
    },
    /// A peer's name, resolved through the embedded node to its `wss://` address.
    Name(String),
}

/// Reads a `[[remote]]`'s `tailnet`: a `wss://` or `ws://` URL (path `/v1/connect` or none; a
/// `ws://` one needs its port), or a peer's MagicDNS name.
pub fn parse_remote_tailnet(value: &str) -> Result<TailnetTarget, String> {
    let value = value.trim();
    let bad = |why: &str| Err(format!("tailnet address {value:?}: {why}"));
    let (tls, rest) = if let Some(r) = value.strip_prefix("wss://") {
        (true, r)
    } else if let Some(r) = value.strip_prefix("ws://") {
        (false, r)
    } else if value.contains("://") || value.contains('/') {
        return bad("use wss://, ws:// or a peer's name");
    } else {
        let name = value.trim_end_matches('.');
        let ok = !name.is_empty()
            && name.len() <= 253
            && name.split('.').all(thurm_proto::tailnet::valid_hostname);
        return if ok {
            Ok(TailnetTarget::Name(name.to_owned()))
        } else {
            bad("not a peer's name")
        };
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    if !(path.is_empty() || path == thurm_proto::tailnet::CONNECT_PATH) {
        return bad("the path must be /v1/connect");
    }
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let Some((addr, after)) = v6.split_once(']') else {
            return bad("unclosed [");
        };
        // Nothing after the bracket but its port.
        let port = match after {
            "" => None,
            p => match p.strip_prefix(':') {
                Some(p) => Some(p),
                None => return bad("bad host"),
            },
        };
        (addr, port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        }
    };
    if host.is_empty() || host.contains(['@', '?', '#', ' ']) {
        return bad("no host");
    }
    let port = match port {
        Some(p) => match p.parse::<u16>() {
            Ok(p) if p > 0 => p,
            _ => return bad("bad port"),
        },
        None if tls => 443,
        None => return bad("a ws:// address needs its port (the host listener's, like :7297)"),
    };
    let shown = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let scheme = if tls { "wss" } else { "ws" };
    let path = thurm_proto::tailnet::CONNECT_PATH;
    let url = if tls && port == 443 {
        format!("{scheme}://{shown}{path}")
    } else {
        format!("{scheme}://{shown}:{port}{path}")
    };
    Ok(TailnetTarget::Url {
        url,
        tls,
        host: host.trim_end_matches('.').to_owned(),
        port,
    })
}

fn default_true() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ClipboardRead {
    #[default]
    Ask,
    Always,
    Never,
}

/// The name the app gives this machine's own daemon; no `[[remote]]` may use it.
pub const LOCAL_HOST: &str = "local";

/// Checks a `[[remote]]` name (it names files and appears in commands).
pub fn validate_remote_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 32 {
        return Err(format!("remote name {name:?} must be 1-32 characters"));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!(
            "remote name {name:?} may only contain letters, digits, '-' and '_'"
        ));
    }
    if name == LOCAL_HOST {
        return Err(format!("{LOCAL_HOST:?} is reserved for this machine"));
    }
    Ok(())
}

/// Checks a `[[remote]]` icon (a preset name or an SF Symbol name; empty resets to default).
pub fn validate_remote_icon(icon: &str) -> Result<(), String> {
    let icon = icon.trim();
    if icon.len() > 64 {
        return Err(format!(
            "remote icon {icon:?} must be at most 64 characters"
        ));
    }
    if icon.chars().any(char::is_control) {
        return Err(format!(
            "remote icon {icon:?} must not contain control characters"
        ));
    }
    Ok(())
}

impl Config {
    pub fn remote(&self, name: &str) -> Option<&RemoteConfig> {
        self.remote.iter().find(|r| r.name == name)
    }

    pub fn command(&self, name: &str) -> Option<&CommandConfig> {
        self.commands.iter().find(|c| c.name == name)
    }

    /// The `[[on]]` hooks for `event`.
    pub fn hooks(&self, event: HookEvent) -> impl Iterator<Item = &EventHook> {
        self.on.iter().filter(move |h| h.event() == Some(event))
    }

    /// Drops the `[[commands]]` and `[[on]]` entries that cannot run, with a warning each: one
    /// mistake there (or an event of a newer Thurm) should not cost the rest of the file.
    fn drop_unusable_entries(&mut self, warnings: &mut Vec<String>) {
        let mut names = std::collections::HashSet::new();
        self.commands.retain(|c| {
            let problem = if c.name.trim().is_empty() {
                Some("has no name")
            } else if c.exec.is_empty() || c.exec[0].is_empty() {
                Some("has no exec")
            } else if !names.insert(c.name.clone()) {
                Some("has the name of an earlier one")
            } else {
                None
            };
            if let Some(p) = problem {
                warnings.push(format!("command {:?} {p}; ignored", c.name));
            }
            problem.is_none()
        });
        self.on.retain(|h| {
            let problem = if h.event().is_none() {
                Some(format!(
                    "unknown event {:?} (known: {})",
                    h.event,
                    HookEvent::ALL.map(HookEvent::name).join(", ")
                ))
            } else if h.exec.is_empty() || h.exec[0].is_empty() {
                Some(format!("{:?} has no exec", h.event))
            } else {
                None
            };
            if let Some(p) = &problem {
                warnings.push(format!("[[on]] {p}; ignored"));
            }
            problem.is_none()
        });
    }

    fn validate(&self) -> Result<(), String> {
        // Numbers the app turns into sizes and pixel counts: a value out of these ranges would
        // be saved and then break (or crash) every launch.
        let f = &self.font;
        let w = &self.window;
        let q = &self.quick_terminal;
        let t = &self.terminal;
        for (key, value, lo, hi) in [
            ("font.size", f.size, 4.0, 200.0),
            ("font.line_height", f.line_height, 0.5, 4.0),
            ("font.letter_spacing", f.letter_spacing, -20.0, 100.0),
            ("window.padding_x", w.padding_x, 0.0, 200.0),
            ("window.padding_y", w.padding_y, 0.0, 200.0),
            ("window.opacity", w.opacity, 0.0, 1.0),
            (
                "window.unfocused_split_dim",
                w.unfocused_split_dim,
                0.0,
                1.0,
            ),
            ("window.pane_gap", w.pane_gap, 0.0, 64.0),
            ("window.sidebar_width", w.sidebar_width, 0.0, 2000.0),
            ("cursor.thickness", self.cursor.thickness, 0.0, 20.0),
            (
                "terminal.scroll_multiplier",
                t.scroll_multiplier,
                0.01,
                100.0,
            ),
            ("quick_terminal.size", q.size, 0.0, 1.0),
            (
                "quick_terminal.animation_duration",
                q.animation_duration,
                0.0,
                5.0,
            ),
            ("quick_terminal.opacity", q.opacity.unwrap_or(1.0), 0.0, 1.0),
        ] {
            check_range(key, value, lo, hi)?;
        }
        for (key, value, hi) in [
            ("window.blur", u64::from(w.blur), 100),
            ("window.columns", u64::from(w.columns), 1000),
            ("window.rows", u64::from(w.rows), 1000),
            ("terminal.scrollback", t.scrollback as u64, 10_000_000),
            (
                "terminal.image_memory_mib",
                t.image_memory_mib as u64,
                16_384,
            ),
        ] {
            if value > hi {
                return Err(format!("{key} = {value} is out of range (at most {hi})"));
            }
        }
        let mut seen = std::collections::HashSet::new();
        for r in &self.remote {
            validate_remote_name(&r.name)?;
            if r.host.trim().is_empty() && r.tailnet.is_none() {
                return Err(format!(
                    "remote {:?} needs a host (its ssh target) or a tailnet address",
                    r.name
                ));
            }
            if r.host.starts_with('-') {
                return Err(format!("remote {:?}: host must not start with '-'", r.name));
            }
            if !seen.insert(r.name.as_str()) {
                return Err(format!("remote {:?} is defined twice", r.name));
            }
            if let Some(icon) = &r.icon {
                validate_remote_icon(icon)?;
            }
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct FontConfig {
    pub family: String,
    /// A face of `family` by its style name ("Semi-Condensed", "Retina ExtraCondensed") used
    /// for regular text; bold and italic then come in the same width. Unset = the regular face.
    pub style: Option<String>,
    pub size: f64,
    /// Render programming ligatures (`calt`/`liga`). Disabling also sets `-calt -liga`.
    pub ligatures: bool,
    /// Extra OpenType features, e.g. `["ss01", "zero", "-dlig"]`.
    pub features: Vec<String>,
    /// Line height multiplier.
    pub line_height: f64,
    /// Extra horizontal spacing in points.
    pub letter_spacing: f64,
    /// Faces for bold / italic / bold italic text (a family or a face name such as
    /// "TX-02 SemiBold ExtraCondensed"); unset = derived from `family`.
    pub family_bold: Option<String>,
    pub family_italic: Option<String>,
    pub family_bold_italic: Option<String>,
    /// Use CoreText font smoothing / "thicken" strokes on dark backgrounds.
    pub thicken: bool,
    /// How much thickening: 0 (none) to 255 (CoreText's full smoothing), like Ghostty.
    pub thicken_strength: u8,
    /// Fallback families tried before the system cascade list.
    pub fallback: Vec<String>,
    /// Fall back to the bundled "Symbols Nerd Font Mono" for icons (Nerd Font code points),
    /// scaled to the cell, so unpatched fonts show Nerd Font glyphs like in Ghostty.
    pub nerd_font_symbols: bool,
}

impl Default for FontConfig {
    fn default() -> Self {
        Self {
            family: "JetBrains Mono".into(),
            style: None,
            size: 16.0,
            ligatures: true,
            features: Vec::new(),
            line_height: 1.0,
            letter_spacing: 0.0,
            family_bold: None,
            family_italic: None,
            family_bold_italic: None,
            thicken: true,
            thicken_strength: 255,
            fallback: vec!["SF Mono".into(), "Menlo".into()],
            nerd_font_symbols: true,
        }
    }
}

/// How a window shows its tabs.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum TabStyle {
    /// Native macOS tabs in the titlebar.
    Native,
    /// A vertical sidebar (grouped by repository, with agent status and git info), like tty7.
    #[default]
    Sidebar,
}

/// How fast pane moves and the chrome animate.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum AnimationSpeed {
    /// `faster` was this speed's name before it became the default.
    #[default]
    #[serde(alias = "faster")]
    Normal,
    /// 1.6 times the normal time (once `fast`).
    #[serde(alias = "fast")]
    Slow,
    /// 2.5 times the normal time.
    Slower,
}

/// What the window chrome sits on when `window.opacity` is below 1 (see `window.blur`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum WindowMaterial {
    /// The terminal background alone (plus `window.blur`, when set).
    #[default]
    Theme,
    /// Behind-window blur under the chrome, as macOS draws it.
    System,
    /// Blur with the terminal background blended over it.
    Blend,
    /// Blur tinted lightly with the terminal background, so the chrome reads as glass.
    Modern,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum OptionAsAlt {
    #[default]
    None,
    Left,
    Right,
    Both,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct WindowConfig {
    pub padding_x: f64,
    pub padding_y: f64,
    /// Background opacity (0..1).
    pub opacity: f64,
    /// Background blur radius (requires opacity < 1).
    pub blur: u32,
    /// The backdrop of the chrome when opacity < 1.
    pub material: WindowMaterial,
    pub option_as_alt: OptionAsAlt,
    /// Initial size of new windows, in cells.
    pub columns: u16,
    pub rows: u16,
    /// Ask before closing a tab/window with a running process.
    pub confirm_close: bool,
    /// Quit the app when its last window closes (the daemon and the session keep running).
    pub quit_after_last_window: bool,
    /// Dim unfocused split panes (0 = off, 1 = fully).
    pub unfocused_split_dim: f64,
    /// Outline the focused split pane in the theme's accent color.
    pub active_pane_border: bool,
    /// Rebalance a tab's splits (as View > Equalize Splits does) when a pane opens or closes.
    pub auto_balance: bool,
    /// Show the per-pane header strip with agent status in splits.
    pub pane_headers: bool,
    /// Space between split panes (and around them) when pane headers show, in points.
    pub pane_gap: f64,
    /// How fast panes open, close, move and zoom, and the chrome eases.
    pub animation_speed: AnimationSpeed,
    pub tab_style: TabStyle,
    /// Width of the tab sidebar in points.
    pub sidebar_width: f64,
    /// List the sidebar's tabs under their git repository.
    pub sidebar_group_by_repo: bool,
    /// List every workspace's tabs in the sidebar, under a header each.
    pub sidebar_all_workspaces: bool,
    /// List the tabs of every host in the sidebar: under a header each, this Mac first, then
    /// each `[[remote]]`, with their workspaces under them.
    pub sidebar_by_host: bool,
    /// With `sidebar_by_host`, the one host listed: empty for every host, `local` for this Mac,
    /// or a `[[remote]]` name.
    pub sidebar_host: String,
    /// List only what is going on, by status: every agent that isn't idle, one row per pane,
    /// and the tabs with progress.
    pub sidebar_active_only: bool,
    /// Single-line rows in the sidebar (icon and title only, hiding the branch/directory line).
    pub sidebar_compact: bool,
    /// Retired: the sidebar's agents panel, replaced by `sidebar_active_only`. Kept so the
    /// configs that still set it load without a warning.
    #[serde(skip_serializing)]
    pub sidebar_agents: bool,
    /// Retired with `sidebar_agents`.
    #[serde(skip_serializing)]
    pub sidebar_agent_rows: u32,
    /// Show what is left of the Claude Code subscription limits at the bottom of the sidebar.
    pub sidebar_usage_claude: bool,
    /// Show what is left of the Codex subscription limits at the bottom of the sidebar.
    pub sidebar_usage_codex: bool,
    pub mouse_navigation_buttons: bool,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            padding_x: 8.0,
            padding_y: 6.0,
            opacity: 1.0,
            blur: 0,
            material: WindowMaterial::Theme,
            option_as_alt: OptionAsAlt::None,
            columns: 110,
            rows: 32,
            confirm_close: true,
            quit_after_last_window: false,
            unfocused_split_dim: 0.25,
            active_pane_border: false,
            auto_balance: true,
            pane_headers: true,
            pane_gap: 6.0,
            animation_speed: AnimationSpeed::Normal,
            tab_style: TabStyle::Sidebar,
            sidebar_width: 240.0,
            sidebar_group_by_repo: true,
            sidebar_all_workspaces: false,
            sidebar_by_host: false,
            sidebar_host: String::new(),
            sidebar_active_only: false,
            sidebar_compact: false,
            sidebar_agents: true,
            sidebar_agent_rows: 5,
            sidebar_usage_claude: false,
            sidebar_usage_codex: false,
            mouse_navigation_buttons: true,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum CursorStyle {
    #[default]
    Block,
    Beam,
    Underline,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct CursorConfig {
    pub style: CursorStyle,
    pub blink: bool,
    /// Beam / underline thickness in points.
    pub thickness: f64,
}

impl Default for CursorConfig {
    fn default() -> Self {
        Self {
            style: CursorStyle::Block,
            blink: false,
            thickness: 2.0,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct ColorConfig {
    /// Built-in theme name or path to a TOML theme file, or `light:NAME,dark:NAME` to follow
    /// the system appearance (see [`ThemeSpec`]).
    pub theme: Option<String>,
    pub foreground: Option<String>,
    pub background: Option<String>,
    pub cursor: Option<String>,
    pub cursor_text: Option<String>,
    pub selection_foreground: Option<String>,
    pub selection_background: Option<String>,
    /// Up to 16 ANSI palette overrides.
    pub palette: Vec<String>,
    /// Draw bold text with the bright palette variant.
    pub bold_is_bright: bool,
    /// Adjust text too close to its background to read.
    pub improve_contrast: bool,
    /// Map RGB and 256-color text to the nearest theme color (and improve contrast).
    pub theme_palette: bool,
    /// Tint the backgrounds programs paint toward the theme background.
    pub blend_backgrounds: bool,
    /// Read theme and program colors as Display P3 instead of sRGB.
    pub display_p3: bool,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Osc52Mode {
    Disabled,
    #[default]
    Copy,
    Paste,
    CopyPaste,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct TerminalConfig {
    /// Scrollback lines kept per pane.
    pub scrollback: usize,
    /// Command to run instead of the login shell, e.g. `["/opt/homebrew/bin/fish", "-l"]`.
    pub shell: Option<Vec<String>>,
    pub env: std::collections::BTreeMap<String, String>,
    /// `TERM` value exported to programs.
    pub term: String,
    /// Inject shell integration (OSC 133 prompt marks, OSC 7 cwd) into zsh, bash and fish.
    pub shell_integration: bool,
    pub osc52: Osc52Mode,
    /// Enable the kitty keyboard protocol.
    pub kitty_keyboard: bool,
    /// Enable the kitty graphics protocol.
    pub kitty_graphics: bool,
    /// Max memory for kitty graphics per pane, in MiB (defaults to 320 on desktop, 64 on iOS).
    pub image_memory_mib: usize,
    /// Characters that end a word for double-click selection.
    pub word_separators: String,
    /// Copy to the clipboard as soon as a selection is made.
    pub copy_on_select: bool,
    /// Lines scrolled per line of wheel/trackpad movement (1 for mouse-reporting and
    /// alternate-screen apps).
    pub scroll_multiplier: f64,
    /// Trackpad scrolling moves the scrollback by fractions of a line.
    pub smooth_scroll: bool,
    /// Tab at a shell prompt shows Thurm's completion menu (commands, flags with descriptions,
    /// paths); Tab goes to the shell when there is nothing to offer.
    pub tab_completion: bool,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            scrollback: 10_000,
            shell: None,
            env: Default::default(),
            term: "xterm-256color".into(),
            shell_integration: true,
            osc52: Osc52Mode::Copy,
            kitty_keyboard: true,
            kitty_graphics: true,
            image_memory_mib: if cfg!(target_os = "ios") { 64 } else { 320 },
            word_separators: ",│`|:\"' ()[]{}<>\t".into(),
            copy_on_select: false,
            scroll_multiplier: 3.0,
            smooth_scroll: true,
            tab_completion: true,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum QuitBehavior {
    /// Closing the app leaves shells running in the daemon; they reattach on next launch.
    #[default]
    Detach,
    /// Quitting the app terminates every shell (the layout is still restored next time).
    Terminate,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct SessionConfig {
    /// Save layout, cwd and agents to disk and restore them after a reboot. Scrollback is not
    /// saved.
    pub persist: bool,
    /// Retired: scrollback is no longer written to disk. Kept so the many configs that still
    /// set it load without a warning.
    #[serde(skip_serializing)]
    pub scrollback_lines: usize,
    pub snapshot_interval_secs: u64,
    pub quit: QuitBehavior,
    /// When a restored pane was running an agent with a `resume` command, run it again.
    pub resume_agents: bool,
    /// Whether and how to resume programs that reported a resume command via OSC 7577.
    pub resume_programs: ResumeProgramsMode,
    /// Include Thurm's built-in trust rules for OSC 7577 program resume.
    pub resume_default_rules: bool,
    /// User trust rules for OSC 7577 program resume (`[[session.resume_rules]]`).
    pub resume_rules: Vec<ResumeRule>,
    /// Exit the daemon this many seconds after the last pane closed (0 = never).
    pub daemon_idle_exit_secs: u64,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            persist: true,
            scrollback_lines: 4000,
            snapshot_interval_secs: 15,
            quit: QuitBehavior::Detach,
            resume_agents: true,
            resume_programs: ResumeProgramsMode::Rules,
            resume_default_rules: true,
            resume_rules: Vec::new(),
            daemon_idle_exit_secs: 0,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct SecurityConfig {
    /// Turn on macOS Secure Keyboard Entry automatically while a password prompt is detected.
    pub auto_secure_input: bool,
    /// Show a lock badge in the pane while secure input is active.
    pub secure_input_indicator: bool,
    /// Ask before pasting text containing newlines into a shell outside bracketed paste.
    pub confirm_multiline_paste: bool,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            auto_secure_input: true,
            secure_input_indicator: true,
            confirm_multiline_paste: true,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct NotificationConfig {
    pub enabled: bool,
    /// Notify when a command running longer than this finishes in an unfocused pane (0 = off).
    pub command_finished_secs: u64,
    /// Honor OSC 9 / OSC 99 / OSC 777 notifications from programs.
    pub program_notifications: bool,
    pub bell_badge: bool,
    /// What an agent in each state does: the tab's indicator, a notification, the Dock badge
    /// and a sound.
    pub working: StateNotice,
    pub waiting: StateNotice,
    pub blocked: StateNotice,
    pub finished: StateNotice,
    pub failed: StateNotice,
    pub idle: StateNotice,
    /// Replaced by `waiting` and `blocked`: `false` still turns their notifications off.
    #[serde(default, skip_serializing)]
    agent_needs_input: Option<bool>,
    /// Replaced by `finished` and `failed`: `false` still turns their notifications off.
    #[serde(default, skip_serializing)]
    agent_done: Option<bool>,
}

impl NotificationConfig {
    /// Turns off the states a `false` legacy switch covers, unless the file writes their row:
    /// an explicit row always wins. `written` are the `[notifications]` keys of the file.
    fn apply_replaced_keys(&mut self, written: &[String]) {
        let free = |state: &str| !written.iter().any(|w| w == state);
        if self.agent_needs_input == Some(false) {
            if free("waiting") {
                self.waiting.notify = false;
            }
            if free("blocked") {
                self.blocked.notify = false;
            }
        }
        if self.agent_done == Some(false) {
            if free("finished") {
                self.finished.notify = false;
            }
            if free("failed") {
                self.failed.notify = false;
            }
        }
    }
}

/// The `[notifications]` keys `text` sets.
fn notification_keys(text: &str) -> Vec<String> {
    toml::from_str::<toml::Table>(text)
        .ok()
        .and_then(|t| {
            t.get("notifications")?
                .as_table()
                .map(|n| n.keys().cloned().collect())
        })
        .unwrap_or_default()
}

/// The states whose notifications the legacy `[notifications]` switches in `text` turn off.
fn legacy_states_off(text: &str) -> Vec<&'static str> {
    let switch = |key: &str| {
        toml::from_str::<toml::Table>(text)
            .ok()
            .and_then(|t| t.get("notifications")?.get(key)?.as_bool())
            == Some(false)
    };
    let mut states = Vec::new();
    if switch("agent_needs_input") {
        states.extend(["waiting", "blocked"]);
    }
    if switch("agent_done") {
        states.extend(["finished", "failed"]);
    }
    states
}

/// One state's row of the notification matrix.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct StateNotice {
    /// Show the state on the pane's tab.
    pub tab_indicator: bool,
    /// Post a desktop notification when an agent enters the state in an unfocused pane.
    pub notify: bool,
    /// Count the pane on the Dock badge until it is seen.
    pub badge: bool,
    /// `"default"`, `"none"`, or a sound file's name (macOS looks it up in `~/Library/Sounds`
    /// and the app bundle).
    pub sound: String,
}

impl Default for StateNotice {
    fn default() -> Self {
        Self {
            tab_indicator: true,
            notify: false,
            badge: false,
            sound: "none".into(),
        }
    }
}

impl Default for NotificationConfig {
    fn default() -> Self {
        let alert = StateNotice {
            tab_indicator: true,
            notify: true,
            badge: true,
            sound: "default".into(),
        };
        Self {
            enabled: true,
            command_finished_secs: 15,
            program_notifications: true,
            bell_badge: true,
            working: StateNotice::default(),
            waiting: alert.clone(),
            blocked: alert.clone(),
            finished: alert.clone(),
            failed: alert,
            idle: StateNotice::default(),
            agent_needs_input: None,
            agent_done: None,
        }
    }
}

/// The states of the notification matrix: what an agent in a pane is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeState {
    Working,
    /// Asks for input.
    Waiting,
    /// Asks for approval (a permission prompt the user can answer).
    Blocked,
    /// Finished a turn, or a program reported it done.
    Finished,
    /// Failed and stopped.
    Failed,
    Idle,
}

impl NoticeState {
    /// The state of an agent with `status`; `prompt` is whether it shows a permission prompt.
    pub fn of(status: AgentStatus, prompt: bool) -> Self {
        match status {
            AgentStatus::Working => Self::Working,
            AgentStatus::Idle => Self::Idle,
            AgentStatus::NeedsInput if prompt => Self::Blocked,
            AgentStatus::NeedsInput => Self::Waiting,
            AgentStatus::Done => Self::Finished,
            AgentStatus::Error => Self::Failed,
        }
    }
}

impl NotificationConfig {
    /// The row for the state `agent` is in.
    pub fn for_agent(&self, agent: &thurm_proto::AgentState) -> &StateNotice {
        self.notice(NoticeState::of(agent.status, agent.permission.is_some()))
    }

    pub fn notice(&self, state: NoticeState) -> &StateNotice {
        match state {
            NoticeState::Working => &self.working,
            NoticeState::Waiting => &self.waiting,
            NoticeState::Blocked => &self.blocked,
            NoticeState::Finished => &self.finished,
            NoticeState::Failed => &self.failed,
            NoticeState::Idle => &self.idle,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct AgentsConfig {
    pub detect: bool,
    /// Milliseconds without output after which a working agent counts as idle.
    pub idle_after_ms: u64,
    /// Name tabs after what the agent session is about (Claude Code's session title; needs
    /// `thurm hooks install`).
    pub session_titles: bool,
    /// Additional / overriding agent definitions.
    pub define: Vec<AgentDef>,
    /// Launch presets shown in the command palette. Defaults to the installed built-ins.
    pub presets: Vec<thurm_proto::AgentPreset>,
    /// Add Thurm's status hooks to an agent's settings when it is launched without them
    /// (`thurm hooks install` does the same by hand).
    pub install_hooks: bool,
}

impl Default for AgentsConfig {
    fn default() -> Self {
        Self {
            detect: true,
            idle_after_ms: 1500,
            session_titles: true,
            define: Vec::new(),
            presets: Vec::new(),
            install_hooks: true,
        }
    }
}

/// Programs other than agents shown with their own icon and name.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct ProgramsConfig {
    /// Recognize the foreground program for pane icons.
    pub detect: bool,
    /// Show the program's display name in place of its process name in titles ("Neovim
    /// package.json" for "nvim package.json").
    pub names: bool,
    /// Additional / overriding program definitions.
    pub define: Vec<ProgramDef>,
}

impl Default for ProgramsConfig {
    fn default() -> Self {
        Self {
            detect: true,
            names: true,
            define: Vec::new(),
        }
    }
}

/// Plugins: what the daemon runs from `plugins/` in the config directory.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct PluginsConfig {
    /// Run plugins at all (init.lua included).
    pub enabled: bool,
    /// Plugins not to start, by name.
    pub disabled: Vec<String>,
    /// Each plugin's own settings (`[plugins.settings.<name>]`), handed to it as they are.
    pub settings: std::collections::BTreeMap<String, toml::Value>,
}

impl Default for PluginsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            disabled: Vec::new(),
            settings: Default::default(),
        }
    }
}

impl PluginsConfig {
    pub fn is_disabled(&self, name: &str) -> bool {
        !self.enabled || self.disabled.iter().any(|d| d == name)
    }
}

/// The directory plugins are found in: `plugins/` in the config directory.
pub fn plugins_dir() -> PathBuf {
    config_dir().join("plugins")
}

/// Apple Intelligence's on-device model (macOS 26+, Apple silicon, Apple Intelligence on).
/// Nothing leaves the Mac, but it is opt-in: `enabled` turns the features below on.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct AiConfig {
    pub enabled: bool,
    /// Name agent tabs after the task when the agent gives the session no title.
    pub titles: bool,
    /// Ask the model whether a quiet agent waits for an answer when no `attention` pattern
    /// matches (agents without hooks).
    pub status: bool,
    /// Say what an agent asks for, and sum up a finished turn, in notifications and the
    /// agent switcher.
    pub notifications: bool,
    /// Explain the last command's output on request (`thurm explain`, Edit > Explain Last
    /// Command).
    pub explain: bool,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            titles: true,
            status: true,
            notifications: true,
            explain: true,
        }
    }
}

impl AiConfig {
    pub fn titles(&self) -> bool {
        self.enabled && self.titles
    }

    pub fn status(&self) -> bool {
        self.enabled && self.status
    }

    pub fn notifications(&self) -> bool {
        self.enabled && self.notifications
    }

    pub fn explain(&self) -> bool {
        self.enabled && self.explain
    }
}

/// Push notifications to the iOS app. The phone registers with `relay` (handed to it in the
/// pairing code, with `code`) and gives each daemon its device id and secret; the daemon then
/// posts agent notices there. Off while `relay` is empty.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct PushConfig {
    /// Base URL of the push relay, e.g. `https://push.example.net`.
    pub relay: String,
    /// Registration code the relay asks of new devices (put in the pairing code).
    pub code: String,
}

/// Serving the daemon over Tailscale through the `thurm-tailnet` helper: as an embedded node with
/// its own name on the tailnet (`enabled`), and through this host's own Tailscale (`host_listen`,
/// `serve_socket`). Every listener admits only callers Tailscale identifies; by default only the
/// account that owns the node or host.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct TailscaleConfig {
    /// Run the embedded node and serve HTTPS on it.
    pub enabled: bool,
    /// The node's name on the tailnet (one DNS label).
    pub hostname: String,
    /// Admit any member of the tailnet, not only the account that enrolled the node.
    pub allow_tailnet_members: bool,
    /// ACL tags the node enrolls with (`tag:name`); needs `allow_tailnet_members`.
    pub advertise_tags: Vec<String>,
    /// A file holding an auth key, to enroll the node without signing in.
    pub auth_key_file: String,
    /// Also listen on this host's tailnet addresses, through its own Tailscale: `:7297`, or one
    /// address `100.64.0.1:7297`. Empty: off.
    pub host_listen: String,
    /// Admit every caller this host's Tailscale identifies, not only the host's owner.
    pub host_allow_identified: bool,
    /// Serve a Unix socket for `tailscale serve` to proxy to as HTTP (identity from its
    /// headers). Needs Tailscale 1.94 or newer; a raw `--tcp` forward to it is refused.
    pub serve_socket: bool,
    /// Serve the browser client on the node's HTTPS address (`https://<node name>/`). Needs
    /// `enabled`.
    pub web: bool,
    /// The coordination server to sign in to, such as a headscale's URL. Empty: Tailscale's.
    pub control_url: String,
    /// While the node has no HTTPS (MagicDNS or certificates off), listen on this tailnet
    /// address without TLS, e.g. `:7297`; the tailnet's WireGuard encrypts it. Empty: off.
    pub plain_listen: String,
}

impl Default for TailscaleConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            hostname: "thurm".into(),
            allow_tailnet_members: false,
            advertise_tags: Vec::new(),
            auth_key_file: String::new(),
            host_listen: String::new(),
            host_allow_identified: false,
            serve_socket: false,
            web: false,
            control_url: String::new(),
            plain_listen: String::new(),
        }
    }
}

/// Automatic updates (Sparkle), read by the app.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct UpdatesConfig {
    pub channel: UpdateChannel,
    /// Look for updates in the background (hourly).
    pub check_automatically: bool,
    /// Download updates in the background and install them when Thurm quits.
    pub download_automatically: bool,
}

impl Default for UpdatesConfig {
    fn default() -> Self {
        Self {
            channel: UpdateChannel::Auto,
            check_automatically: true,
            download_automatically: false,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    /// The channel of the installed build: a tip build keeps getting tip builds.
    #[default]
    Auto,
    /// Tagged releases.
    Release,
    /// A build of every commit to main (and every release).
    Tip,
}

/// The quick terminal: a window that slides in from a screen edge on a global hotkey, read by
/// the app.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct QuickTerminalConfig {
    /// Global shortcut that shows and hides it, like `"ctrl+grave"`; empty for none (Window >
    /// Quick Terminal still works).
    pub hotkey: String,
    pub position: QuickTerminalPosition,
    /// Fraction of the screen it takes (its height at the top or bottom, its width at the
    /// left or right, both in the center).
    pub size: f64,
    /// Hide it when another app or another Thurm window takes focus.
    pub autohide: bool,
    pub screen: QuickTerminalScreen,
    /// Slide animation length in seconds (0 = none).
    pub animation_duration: f64,
    /// Background opacity (0..1); unset: `window.opacity`.
    pub opacity: Option<f64>,
}

impl Default for QuickTerminalConfig {
    fn default() -> Self {
        Self {
            hotkey: String::new(),
            position: QuickTerminalPosition::Top,
            size: 0.4,
            autohide: true,
            screen: QuickTerminalScreen::Mouse,
            animation_duration: 0.2,
            opacity: None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum QuickTerminalPosition {
    #[default]
    Top,
    Bottom,
    Left,
    Right,
    Center,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum QuickTerminalScreen {
    /// The screen with the mouse pointer.
    #[default]
    Mouse,
    /// The screen with the menu bar.
    Main,
}

#[derive(Debug)]
pub struct ConfigError {
    pub path: PathBuf,
    pub message: String,
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.message)
    }
}

impl std::error::Error for ConfigError {}

/// `~/.config/thurm` (honoring `XDG_CONFIG_HOME` and `THURM_CONFIG_DIR`).
pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("THURM_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(dir).join("thurm");
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("/"))
        .join(".config")
        .join("thurm")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

/// Per-user state directory for snapshots
/// (`~/Library/Application Support/Thurm` on macOS and in the iOS app's container,
/// `~/.local/state/thurm` elsewhere).
pub fn state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("THURM_STATE_DIR") {
        return PathBuf::from(dir);
    }
    #[cfg(target_vendor = "apple")]
    {
        dirs::data_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("Thurm")
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        dirs::state_dir()
            .or_else(dirs::data_local_dir)
            .unwrap_or_else(std::env::temp_dir)
            .join("thurm")
    }
}

/// `<state>-keys`, next to the state directory `state` and never inside it: a trailing
/// separator (`/srv/thurm/state/`) would otherwise make it `<state>/-keys`, which copies of the
/// state directory carry along with the evidence the key signs.
fn keys_beside(state: &Path) -> PathBuf {
    let mut name = state.components().collect::<PathBuf>().into_os_string();
    name.push("-keys");
    PathBuf::from(name)
}

/// Where the daemon keeps the key that digests and seals saved program resume records: outside
/// the state directory, so `session.json` and a copy of it never carry what opens them.
/// `THURM_KEY_DIR` overrides it; with `THURM_STATE_DIR` set it is that directory's `-keys`
/// sibling, else `~/Library/Application Support/Thurm Keys` on macOS and
/// `~/.local/share/thurm/keys` elsewhere (the data directory, not the state or config one).
/// A default that falls inside the state directory (`XDG_DATA_HOME` and `XDG_STATE_HOME` the
/// same directory) gives way to the `-keys` sibling; an override inside it is an error.
pub fn resume_key_dir() -> Result<PathBuf, String> {
    let state = state_dir();
    let over = std::env::var_os("THURM_KEY_DIR").map(PathBuf::from);
    let default = if std::env::var_os("THURM_STATE_DIR").is_some() {
        keys_beside(&state)
    } else {
        default_key_dir()
    };
    key_dir_outside(&state, over, default)
}

#[cfg(target_vendor = "apple")]
fn default_key_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("Thurm Keys")
}

#[cfg(not(target_vendor = "apple"))]
fn default_key_dir() -> PathBuf {
    dirs::data_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("thurm")
        .join("keys")
}

/// `over` (or else `default`, or else `state`'s `-keys` sibling) unless it resolves to `state`
/// or a directory in it, symlinks followed as far as the paths exist. What it returns is the
/// resolved path, the one that was checked.
fn key_dir_outside(
    state: &Path,
    over: Option<PathBuf>,
    default: PathBuf,
) -> Result<PathBuf, String> {
    // A path that does not resolve (a dangling symlink on it) counts as inside.
    let outside = {
        let state = resolve_existing(state);
        move |dir: &Path| {
            resolve_existing(dir).filter(|d| state.as_ref().is_some_and(|s| !d.starts_with(s)))
        }
    };
    if let Some(dir) = over {
        return outside(&dir).ok_or_else(|| {
            format!(
                "THURM_KEY_DIR {} is inside the state directory {} or does not resolve",
                dir.display(),
                state.display()
            )
        });
    }
    if let Some(dir) = outside(&default) {
        return Ok(dir);
    }
    outside(&keys_beside(state)).ok_or_else(|| {
        format!(
            "no key directory outside the state directory {}",
            state.display()
        )
    })
}

/// `path` made absolute and resolved component by component the way the system does: each
/// symlink is followed before a `..` after it applies, and the part that does not exist yet is
/// appended as named. `None` when a dangling symlink is on it (where it leads is not known).
fn resolve_existing(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut abs = std::env::current_dir().unwrap_or_default();
    abs.push(path);
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::CurDir => continue,
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
        match std::fs::canonicalize(&out) {
            Ok(real) => out = real,
            // Missing, not a dangling symlink: the rest is made as named.
            Err(_) if std::fs::symlink_metadata(&out).is_err() => {}
            Err(_) => return None,
        }
    }
    Some(out)
}

/// The dial socket's file name, beside the daemon's socket.
pub const TAILNET_DIAL_SOCKET: &str = "tailnet-dial.sock";

/// Where this machine's processes dial tailnet peers through the daemon's embedded node
/// (served by its `thurm-tailnet` helper while the daemon runs one).
#[cfg(unix)]
pub fn tailnet_dial_socket_path() -> PathBuf {
    socket_path().with_file_name(TAILNET_DIAL_SOCKET)
}

/// Unix socket of the daemon. Short enough for `sun_path` (104 bytes on macOS).
///
/// In `$XDG_RUNTIME_DIR` when set; else on macOS in the per-user temporary directory, which no
/// other user can create or enter, on Linux in `/run/user/<uid>` when it exists (sessions
/// without logind, such as Tailscale SSH's, do not set the variable but must find the same
/// daemon), and elsewhere in `/tmp/thurm-<uid>` (checked by [`private_dir_ok`] before use). A
/// daemon started by an earlier Thurm keeps answering on the old `/tmp` socket until it exits,
/// and is used there meanwhile.
#[cfg(unix)]
pub fn socket_path() -> PathBuf {
    if let Some(p) = std::env::var_os("THURM_SOCKET") {
        return PathBuf::from(p);
    }
    let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let preferred = socket_dir_for(xdg.as_deref(), &run_user_dir()).join("thurmd.sock");
    match xdg {
        Some(_) => preferred,
        None => live_socket(preferred, legacy_socket_dir().join("thurmd.sock")),
    }
}

/// `preferred`, unless only `legacy` (in a private directory) has a daemon of ours answering.
#[cfg(unix)]
fn live_socket(preferred: PathBuf, legacy: PathBuf) -> PathBuf {
    if legacy != preferred
        && !socket_answers(&preferred)
        && legacy.parent().is_some_and(private_dir_ok)
        && socket_answers(&legacy)
    {
        legacy
    } else {
        preferred
    }
}

/// The directory of the default daemon socket (see [`socket_path`]).
#[cfg(unix)]
pub fn default_socket_dir() -> PathBuf {
    let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    socket_dir_for(xdg.as_deref(), &run_user_dir())
}

/// [`default_socket_dir`] for a session's `$XDG_RUNTIME_DIR` and the user's `/run/user/<uid>`.
#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
fn socket_dir_for(xdg_runtime_dir: Option<&Path>, run_user: &Path) -> PathBuf {
    if let Some(dir) = xdg_runtime_dir {
        return dir.join(format!("thurm-{}", uid()));
    }
    #[cfg(target_os = "macos")]
    if let Some(tmp) = darwin_user_temp_dir() {
        return tmp.join("thurm");
    }
    #[cfg(target_os = "linux")]
    if private_dir_ok(run_user) {
        return run_user.join(format!("thurm-{}", uid()));
    }
    legacy_socket_dir()
}

/// Where systemd-logind keeps the user's runtime directory (`$XDG_RUNTIME_DIR` in its sessions).
#[cfg(unix)]
fn run_user_dir() -> PathBuf {
    PathBuf::from(format!("/run/user/{}", uid()))
}

#[cfg(unix)]
fn legacy_socket_dir() -> PathBuf {
    PathBuf::from(format!("/tmp/thurm-{}", uid()))
}

/// `confstr(_CS_DARWIN_USER_TEMP_DIR)`: `/var/folders/…/T/`, private to the user.
#[cfg(target_os = "macos")]
fn darwin_user_temp_dir() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut buf = vec![0u8; 1024];
    let n = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_TEMP_DIR,
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if n == 0 || n > buf.len() {
        return None;
    }
    buf.truncate(n - 1);
    let dir = PathBuf::from(std::ffi::OsString::from_vec(buf));
    dir.is_absolute().then_some(dir)
}

/// Whether a daemon of this user answers on `socket`.
#[cfg(unix)]
fn socket_answers(socket: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(socket).is_ok_and(|s| peer_is_same_user(&s))
}

/// Whether `dir` is a real directory (not a symlink) owned by this user that nobody else can
/// enter: where the daemon socket may live.
#[cfg(unix)]
pub fn private_dir_ok(dir: &Path) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    std::fs::symlink_metadata(dir).is_ok_and(|m| {
        m.file_type().is_dir() && m.uid() == uid() && m.permissions().mode() & 0o077 == 0
    })
}

/// Creates `dir` (mode 0700) if missing, and checks it with [`private_dir_ok`]: a directory
/// another user created first (in `/tmp`) must not hold our socket.
#[cfg(unix)]
pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    if private_dir_ok(dir) {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "{} is not a private directory owned by you (0700, not a symlink)",
                dir.display()
            ),
        ))
    }
}

/// Whether the process at the other end of `stream` runs as this user.
#[cfg(unix)]
pub fn peer_is_same_user(stream: &std::os::unix::net::UnixStream) -> bool {
    peer_uid(stream).is_some_and(|u| u == uid())
}

/// Whether the process at the other end of `stream` may use this user's daemon: this user, or
/// root, which can act as this user anyway. Tailscale SSH dials a forwarded socket from
/// `tailscaled`, which runs as root.
#[cfg(unix)]
pub fn peer_may_use_daemon(stream: &std::os::unix::net::UnixStream) -> bool {
    peer_uid(stream).is_some_and(|u| u == uid() || u == 0)
}

#[cfg(unix)]
pub fn peer_uid(stream: &std::os::unix::net::UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    #[cfg(target_os = "linux")]
    unsafe {
        let mut cred: libc::ucred = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        (libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        ) == 0)
            .then_some(cred.uid)
    }
    #[cfg(not(target_os = "linux"))]
    unsafe {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        (libc::getpeereid(fd, &mut uid, &mut gid) == 0).then_some(uid)
    }
}

/// The pid of the process at the other end of `stream`, where the system says it (Linux's
/// `SO_PEERCRED`, Apple's `LOCAL_PEERPID`).
#[cfg(unix)]
pub fn peer_pid(stream: &std::os::unix::net::UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    #[cfg(target_os = "linux")]
    unsafe {
        let mut cred: libc::ucred = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        (libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        ) == 0
            && cred.pid > 0)
            .then_some(cred.pid as u32)
    }
    #[cfg(target_vendor = "apple")]
    unsafe {
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        (libc::getsockopt(
            fd,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut len,
        ) == 0
            && pid > 0)
            .then_some(pid as u32)
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    {
        let _ = fd;
        None
    }
}

/// Where the app keeps its end of each remote tunnel (`<name>.sock`) and the tunnel's state
/// (`<name>.state`, read by `thurm --remote`): `~/Library/Caches/Thurm/remote` on macOS,
/// `$XDG_CACHE_HOME/thurm/remote` elsewhere. `THURM_REMOTE_DIR` overrides it.
pub fn remote_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("THURM_REMOTE_DIR") {
        return PathBuf::from(dir);
    }
    #[cfg(target_vendor = "apple")]
    let base = dirs::cache_dir().map(|d| d.join("Thurm"));
    #[cfg(not(target_vendor = "apple"))]
    let base = dirs::cache_dir().map(|d| d.join("thurm"));
    base.unwrap_or_else(std::env::temp_dir).join("remote")
}

/// The local end of `name`'s tunnel.
pub fn remote_socket_path(name: &str) -> PathBuf {
    remote_dir().join(format!("{name}.sock"))
}

/// Left by adding `name` (`thurm remote add`, Add Host…): the app opens a first workspace on
/// the host when it connects with no panes, and removes the file once it has connected.
pub fn remote_added_path(name: &str) -> PathBuf {
    remote_dir().join(format!("{name}.added"))
}

/// Marks `name` as just added (see [`remote_added_path`]).
pub fn mark_remote_added(name: &str) -> std::io::Result<()> {
    let path = remote_added_path(name);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, b"")
}

/// Whether `name` was just added, keeping the mark.
pub fn remote_added(name: &str) -> bool {
    remote_added_path(name).exists()
}

/// Whether `name` was just added, forgetting it: true once.
pub fn take_remote_added(name: &str) -> bool {
    std::fs::remove_file(remote_added_path(name)).is_ok()
}

/// This user's daemon identifier (`daemon-id` in [`state_dir`]): made up once, then the same
/// for every daemon and `thurm` of the user on this machine, across restarts and upgrades.
pub fn daemon_id() -> std::io::Result<String> {
    daemon_id_in(&state_dir())
}

fn daemon_id_in(dir: &Path) -> std::io::Result<String> {
    use std::io::{Read, Write};
    let path = dir.join("daemon-id");
    let read = |p: &Path| -> std::io::Result<Option<String>> {
        let id = std::fs::read_to_string(p)?.trim().to_owned();
        Ok((!id.is_empty()).then_some(id))
    };
    if let Ok(Some(id)) = read(&path) {
        return Ok(id);
    }
    std::fs::create_dir_all(dir)?;
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    // Written beside it and linked into place: of two first runs at once, one id wins and
    // both return it.
    let tmp = dir.join(format!("daemon-id.{id}"));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(id.as_bytes())?;
        f.write_all(b"\n")?;
    }
    let linked = std::fs::hard_link(&tmp, &path);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => Ok(id),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => read(&path)?
            .ok_or_else(|| std::io::Error::other(format!("{} is empty", path.display()))),
        Err(e) => Err(e),
    }
}

/// The tunnel state the app writes for `name` (JSON, see `thurm-remote`).
pub fn remote_state_path(name: &str) -> PathBuf {
    remote_dir().join(format!("{name}.state"))
}

#[cfg(unix)]
fn uid() -> u32 {
    unsafe { libc::getuid() }
}

/// The theme chosen in this process when the config file cannot record it (read-only, e.g.
/// managed by Nix or Home Manager): [`Config::load`] puts it over the file's for this session.
static SESSION_THEME: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Sets (or with `None` clears) the session's theme, as [`SESSION_THEME`].
pub fn set_session_theme(spec: Option<&ThemeSpec>) {
    *SESSION_THEME.lock().unwrap_or_else(|e| e.into_inner()) = spec.map(ThemeSpec::to_string);
}

fn with_session_theme(mut cfg: Config) -> Config {
    if let Some(spec) = SESSION_THEME.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        cfg.colors.theme = Some(spec);
    }
    cfg
}

impl Config {
    /// Load the config file; a missing file yields the defaults.
    pub fn load() -> Result<Config, ConfigError> {
        Self::load_with_warnings().map(|(cfg, _)| cfg)
    }

    pub fn load_from(path: &Path) -> Result<Config, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).map_err(|message| ConfigError {
                path: path.to_owned(),
                message,
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(ConfigError {
                path: path.to_owned(),
                message: e.to_string(),
            }),
        }
    }

    pub fn parse(text: &str) -> Result<Config, String> {
        Self::parse_with_warnings(text).map(|(cfg, _)| cfg)
    }

    /// Like [`Config::parse`], plus the keys it didn't know (a typo, or a setting of a newer
    /// Thurm): they are ignored, with a warning, instead of failing the whole file.
    pub fn parse_with_warnings(text: &str) -> Result<(Config, Vec<String>), String> {
        let mut unknown = Vec::new();
        let de = toml::Deserializer::parse(text).map_err(|e| e.to_string())?;
        let mut cfg: Config = serde_ignored::deserialize(de, |path| {
            unknown.push(format!("unknown setting `{path}` ignored"));
        })
        .map_err(|e| e.to_string())?;
        cfg.notifications
            .apply_replaced_keys(&notification_keys(text));
        cfg.validate()?;
        cfg.drop_unusable_entries(&mut unknown);
        unknown.extend(resume_rule_warnings(
            cfg.session.resume_default_rules,
            &cfg.session.resume_rules,
        ));
        Ok((cfg, unknown))
    }

    /// Like [`Config::parse`], but an unknown key is an error: for text Thurm writes (`thurm
    /// set`, remotes), where a typo must not be saved.
    pub fn parse_strict(text: &str) -> Result<Config, String> {
        let (cfg, warnings) = Self::parse_with_warnings(text)?;
        match warnings.first() {
            Some(w) => Err(w.clone()),
            None => Ok(cfg),
        }
    }

    /// Like [`Config::load`], with the warnings of [`Config::parse_with_warnings`].
    pub fn load_with_warnings() -> Result<(Config, Vec<String>), ConfigError> {
        Self::load_with_warnings_from(&config_path())
    }

    /// The config file at `path`, with the settings overlay beside it merged over it (see
    /// `overlay`), as [`Config::load_with_warnings`] reads it; the session's theme over both.
    fn load_with_warnings_from(path: &Path) -> Result<(Config, Vec<String>), ConfigError> {
        let path = path.to_owned();
        let fail = |message: String| ConfigError {
            path: path.clone(),
            message,
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(fail(e.to_string())),
        };
        let overlay_path = overlay::path_beside(&path);
        // Whether program resume settings in the overlay may have been lost: it could not be
        // read or parsed, or one of them was left out.
        let (text, mut warnings, resume_lost) = match overlay::read_for_load(&overlay_path) {
            Ok(overlay) => {
                let merged = overlay::merge(&text, &overlay).map_err(fail)?;
                let lost = merged
                    .rejected
                    .iter()
                    .any(|k| k == "*" || k == "session" || k.starts_with("session.resume"));
                (merged.text, merged.warnings, lost)
            }
            Err(e) => (text, vec![format!("{}: {e}", overlay_path.display())], true),
        };
        let (mut cfg, unknown) = Self::parse_with_warnings(&text).map_err(fail)?;
        warnings.extend(unknown);
        // It may have been the overlay that turned program resume off: the base config (or the
        // defaults) must not run a saved command the user meant to stop.
        if resume_lost && cfg.session.resume_programs != ResumeProgramsMode::Off {
            cfg.session.resume_programs = ResumeProgramsMode::Off;
            warnings.push(format!(
                "{}: program resume is off until it loads",
                overlay_path.display()
            ));
        }
        Ok((with_session_theme(cfg), warnings))
    }

    pub fn theme_spec(&self) -> ThemeSpec {
        ThemeSpec::parse(self.colors.theme.as_deref().unwrap_or(DEFAULT_THEME))
    }

    /// The effective color theme for the given system appearance: the named theme with
    /// per-color overrides applied.
    pub fn theme_for(&self, dark: bool) -> Theme {
        let mut theme = load_theme(self.theme_spec().name(dark))
            .unwrap_or_else(|_| builtin_theme(DEFAULT_THEME).expect("default theme"));
        let c = &self.colors;
        let set = |slot: &mut u32, v: &Option<String>| {
            if let Some(rgb) = v.as_deref().and_then(parse_color) {
                *slot = rgb;
            }
        };
        set(&mut theme.foreground, &c.foreground);
        set(&mut theme.background, &c.background);
        set(&mut theme.cursor, &c.cursor);
        set(&mut theme.cursor_text, &c.cursor_text);
        set(&mut theme.selection_foreground, &c.selection_foreground);
        set(&mut theme.selection_background, &c.selection_background);
        for (i, v) in c.palette.iter().take(16).enumerate() {
            if let Some(rgb) = parse_color(v) {
                theme.palette[i] = rgb;
            }
        }
        theme
    }

    /// Built-in agent definitions merged with user definitions (same `kind` overrides).
    pub fn agent_defs(&self) -> Vec<AgentDef> {
        let mut defs = builtin_agents();
        for user in &self.agents.define {
            if let Some(existing) = defs.iter_mut().find(|d| d.kind == user.kind) {
                *existing = user.clone();
            } else {
                defs.push(user.clone());
            }
        }
        defs
    }

    /// User program definitions ahead of the built-ins (same `id` overrides).
    pub fn program_defs(&self) -> Vec<ProgramDef> {
        let user = &self.programs.define;
        let builtins = builtin_programs()
            .into_iter()
            .filter(|b| !user.iter().any(|d| d.id == b.id));
        user.iter().cloned().chain(builtins).collect()
    }

    /// Effective trust rules for OSC 7577 program resume.
    pub fn resume_rules(&self) -> Vec<ResumeRule> {
        resolve_resume_rules(self.session.resume_default_rules, &self.session.resume_rules)
    }

    /// Launch presets: explicit ones from the config, otherwise one per built-in agent
    /// whose executable is on `PATH`.
    pub fn agent_presets(&self) -> Vec<thurm_proto::AgentPreset> {
        if !self.agents.presets.is_empty() {
            return self.agents.presets.clone();
        }
        self.agent_defs()
            .into_iter()
            .filter_map(|d| {
                let launch = d.launch.clone()?;
                let exe = launch.first()?;
                which(exe)?;
                Some(thurm_proto::AgentPreset {
                    name: d.name,
                    command: launch,
                })
            })
            .collect()
    }

    /// OpenType feature list handed to CoreText.
    pub fn font_features(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.font.ligatures {
            out.push("-calt".to_owned());
            out.push("-liga".to_owned());
            out.push("-dlig".to_owned());
        }
        out.extend(self.font.features.iter().cloned());
        out
    }

    /// JSON consumed by the Swift UI (theme resolved for the given appearance included).
    pub fn ui_json(&self, dark: bool) -> String {
        #[derive(Serialize)]
        struct Ui<'a> {
            config: &'a Config,
            theme: Theme,
            theme_spec: ThemeSpec,
            themes: Vec<ThemeInfo>,
            font_features: Vec<String>,
            agent_presets: Vec<thurm_proto::AgentPreset>,
            config_path: String,
            program_icons: std::collections::BTreeMap<&'static str, &'static str>,
        }
        serde_json::to_string(&Ui {
            config: self,
            theme: self.theme_for(dark),
            theme_spec: self.theme_spec(),
            themes: theme_list(),
            font_features: self.font_features(),
            agent_presets: self.agent_presets(),
            config_path: config_path().display().to_string(),
            program_icons: programs::marks().collect(),
        })
        .expect("serializable")
    }
}

pub fn expand_home(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(path)
}

/// Locate an executable on `PATH` (plus common macOS install locations that GUI apps miss).
pub fn which(exe: &str) -> Option<PathBuf> {
    if exe.contains('/') {
        let p = expand_home(exe);
        return p.is_file().then_some(p);
    }
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    for extra in [
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "~/.local/bin",
        "~/.npm-global/bin",
        "~/.bun/bin",
        "~/.cargo/bin",
    ] {
        dirs.push(expand_home(extra));
    }
    dirs.into_iter().map(|d| d.join(exe)).find(|p| p.is_file())
}

/// Parse `#rrggbb`, `rrggbb`, `0xrrggbb` or `#rgb`.
pub fn parse_color(s: &str) -> Option<u32> {
    let s = s.trim();
    let hex = s
        .strip_prefix('#')
        .or_else(|| s.strip_prefix("0x"))
        .unwrap_or(s);
    match hex.len() {
        6 => u32::from_str_radix(hex, 16).ok(),
        3 => {
            let v = u32::from_str_radix(hex, 16).ok()?;
            let (r, g, b) = ((v >> 8) & 0xf, (v >> 4) & 0xf, v & 0xf);
            Some((r * 17) << 16 | (g * 17) << 8 | (b * 17))
        }
        _ => None,
    }
}

pub const DEFAULT_THEME: &str = "thurm";

/// The `colors.theme` value: one theme, or Ghostty-style `light:NAME,dark:NAME` to follow the
/// system appearance. Both halves are equal for a single theme.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct ThemeSpec {
    pub light: String,
    pub dark: String,
}

impl ThemeSpec {
    pub fn single(name: &str) -> Self {
        Self {
            light: name.to_owned(),
            dark: name.to_owned(),
        }
    }

    pub fn parse(s: &str) -> Self {
        let (mut light, mut dark, mut plain) = (None, None, None);
        for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            if let Some(v) = part.strip_prefix("light:") {
                light = Some(v.trim().to_owned());
            } else if let Some(v) = part.strip_prefix("dark:") {
                dark = Some(v.trim().to_owned());
            } else {
                plain = Some(part.to_owned());
            }
        }
        let fallback = plain
            .or_else(|| dark.clone())
            .or_else(|| light.clone())
            .unwrap_or_else(|| DEFAULT_THEME.to_owned());
        Self {
            light: light.unwrap_or_else(|| fallback.clone()),
            dark: dark.unwrap_or(fallback),
        }
    }

    /// Checks that both halves name a built-in theme or a readable theme file.
    pub fn validate(&self) -> Result<(), String> {
        load_theme(&self.light)?;
        load_theme(&self.dark)?;
        Ok(())
    }

    pub fn follows_appearance(&self) -> bool {
        self.light != self.dark
    }

    pub fn name(&self, dark: bool) -> &str {
        if dark { &self.dark } else { &self.light }
    }
}

impl std::fmt::Display for ThemeSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.follows_appearance() {
            write!(f, "light:{},dark:{}", self.light, self.dark)
        } else {
            f.write_str(&self.dark)
        }
    }
}

/// A built-in theme by name, or a theme file by path.
pub fn load_theme(name: &str) -> Result<Theme, String> {
    if let Some(t) = builtin_theme(name) {
        return Ok(t);
    }
    Theme::load_file(&expand_home(name)).map_err(|e| format!("unknown theme {name:?}: {e}"))
}

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct ThemeInfo {
    pub name: String,
    pub dark: bool,
    /// One of Thurm's own themes, rather than from the bundled collection.
    pub own: bool,
}

/// Built-in themes (Thurm's own, then the collection) with their light/dark classification.
pub fn theme_list() -> Vec<ThemeInfo> {
    builtin_theme_names()
        .into_iter()
        .filter_map(|n| builtin_theme(&n))
        .map(|t| ThemeInfo {
            dark: t.is_dark(),
            own: themes::is_own_theme(&t.name),
            name: t.name,
        })
        .collect()
}

/// Returns `text` (a config file) with `colors.theme` set to `spec`, keeping comments and
/// formatting. Fails if the result would not be a valid config.
pub fn with_theme(text: &str, spec: &ThemeSpec) -> Result<String, String> {
    with_setting(text, "colors.theme", &format!("{:?}", spec.to_string()))
}

/// Returns `text` (a config file) with `key` ("section.name") set to `value`, a TOML value
/// literal (`"sidebar"`, `240.0`, `true`), keeping comments and formatting. Fails if the
/// result is not a valid config.
pub fn with_setting(text: &str, key: &str, value: &str) -> Result<String, String> {
    let (section, name) = key
        .split_once('.')
        .filter(|(s, n)| !s.is_empty() && !n.is_empty() && !n.contains('.'))
        .ok_or_else(|| format!("expected section.key, got {key:?}"))?;
    let value: toml_edit::Value = value.parse().map_err(|e| format!("{value:?}: {e}"))?;
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e| format!("{e}"))?;
    let table = doc
        .entry(section)
        .or_insert_with(toml_edit::table)
        .as_table_like_mut()
        .ok_or_else(|| format!("[{section}] is not a table"))?;
    match table.get_mut(name).and_then(toml_edit::Item::as_value_mut) {
        // Replace just the value: the key keeps its leading comment, the value its trailing one.
        Some(existing) => {
            let decor = existing.decor().clone();
            *existing = value;
            *existing.decor_mut() = decor;
        }
        None => {
            table.insert(name, toml_edit::Item::Value(value));
        }
    }
    let out = doc.to_string();
    check_edit(text, &out)?;
    Ok(out)
}

/// A command-line value as a TOML literal: anything TOML parses as a value is used as is
/// (`true`, `240.0`, `"x"`), a bare word becomes a string.
pub fn value_literal(v: &str) -> String {
    if v.parse::<toml_edit::Value>().is_ok() {
        v.to_owned()
    } else {
        toml_edit::Value::from(v).to_string()
    }
}

/// Persist `spec` as the theme in the config file (created from the default if missing).
pub fn write_theme(spec: &ThemeSpec) -> Result<(), String> {
    write_setting(
        "colors.theme",
        &toml_edit::Value::from(spec.to_string()).to_string(),
    )
}

/// Persist one setting (see [`with_setting`]) in the config file, or in the settings overlay
/// when the overlay already sets it (it would win over the file otherwise).
pub fn write_setting(key: &str, value: &str) -> Result<(), String> {
    let config = config_path();
    if overlay_holds(&config, key) {
        return overlay::write(&config, key, Some(value));
    }
    edit_config(|text| with_setting(text, key, value))
}

/// Whether the settings overlay beside `config` sets `key`. An overlay that can't be read is
/// skipped by loading too (with a warning), so it holds nothing here either.
fn overlay_holds(config: &Path, key: &str) -> bool {
    overlay::read(&overlay::path_beside(config)).is_ok_and(|text| overlay::holds(&text, key))
}

/// Returns `text` (a config file) with a `[[remote]]` entry for `remote` added, keeping
/// comments and formatting. Fails when the name is taken or the result is invalid.
pub fn with_remote_added(text: &str, remote: &RemoteConfig) -> Result<String, String> {
    validate_remote_name(&remote.name)?;
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e| format!("{e}"))?;
    let item = doc
        .entry("remote")
        .or_insert_with(|| toml_edit::Item::ArrayOfTables(Default::default()));
    let tables = item
        .as_array_of_tables_mut()
        .ok_or("`remote` is not an array of tables ([[remote]])")?;
    if tables
        .iter()
        .any(|t| t.get("name").and_then(|v| v.as_str()) == Some(remote.name.as_str()))
    {
        return Err(format!("a remote named {:?} exists already", remote.name));
    }
    let mut t = toml_edit::Table::new();
    t["name"] = toml_edit::value(remote.name.as_str());
    if let Some(host) = remote.ssh_target() {
        t["host"] = toml_edit::value(host);
    }
    if let Some(sock) = &remote.socket {
        t["socket"] = toml_edit::value(sock.as_str());
    }
    if let Some(tailnet) = &remote.tailnet {
        t["tailnet"] = toml_edit::value(tailnet.as_str());
    }
    if !remote.enabled {
        t["enabled"] = toml_edit::value(false);
    }
    if remote.clipboard_read != ClipboardRead::Ask {
        t["clipboard_read"] = toml_edit::value(match remote.clipboard_read {
            ClipboardRead::Always => "always",
            ClipboardRead::Never => "never",
            ClipboardRead::Ask => "ask",
        });
    }
    if !remote.forward_links {
        t["forward_links"] = toml_edit::value(false);
    }
    if let Some(id) = &remote.daemon_id {
        t["daemon_id"] = toml_edit::value(id.as_str());
    }
    if let Some(icon) = remote
        .icon
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        validate_remote_icon(icon)?;
        t["icon"] = toml_edit::value(icon);
    }
    tables.push(t);
    let out = doc.to_string();
    check_edit(text, &out)?;
    Ok(out)
}

/// Returns `text` without the `[[remote]]` entry named `name`.
pub fn with_remote_removed(text: &str, name: &str) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e| format!("{e}"))?;
    let tables = doc
        .get_mut("remote")
        .and_then(toml_edit::Item::as_array_of_tables_mut)
        .ok_or_else(|| format!("no remote named {name:?}"))?;
    let before = tables.len();
    tables.retain(|t| t.get("name").and_then(|v| v.as_str()) != Some(name));
    if tables.len() == before {
        return Err(format!("no remote named {name:?}"));
    }
    if tables.is_empty() {
        doc.remove("remote");
    }
    let out = doc.to_string();
    check_edit(text, &out)?;
    Ok(out)
}

/// Returns `text` with `key` of the `[[remote]]` named `name` set to `value` (a TOML literal).
pub fn with_remote_setting(
    text: &str,
    name: &str,
    key: &str,
    value: &str,
) -> Result<String, String> {
    let value: toml_edit::Value = value.parse().map_err(|e| format!("{value:?}: {e}"))?;
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e| format!("{e}"))?;
    let table = doc
        .get_mut("remote")
        .and_then(toml_edit::Item::as_array_of_tables_mut)
        .and_then(|ts| {
            ts.iter_mut()
                .find(|t| t.get("name").and_then(|v| v.as_str()) == Some(name))
        })
        .ok_or_else(|| format!("no remote named {name:?}"))?;
    // Another destination: the daemon recorded when it was added may not be the one there, so
    // it is forgotten; the next connection says which daemon is (see `saved_daemon_id`).
    let old = table
        .get(key)
        .and_then(toml_edit::Item::as_str)
        .unwrap_or("");
    if matches!(key, "host" | "tailnet" | "socket")
        && old.trim() != value.as_str().unwrap_or("").trim()
    {
        table.remove("daemon_id");
    }
    if key == "icon" && value.as_str().is_some_and(|s| s.trim().is_empty()) {
        table.remove("icon");
    } else {
        table[key] = toml_edit::Item::Value(value);
    }
    let out = doc.to_string();
    check_edit(text, &out)?;
    Ok(out)
}

/// Rewrites the `[[remote]]` hosts with `edit` (see [`with_remote_added`]). They are in
/// config.toml, unless config.toml can't be written (a Home Manager link into the Nix store) or
/// the settings overlay already sets `remote`, which replaces config.toml's hosts: then the
/// edit goes to the overlay, which starts from config.toml's hosts. Returns the file edited.
pub fn edit_remotes(edit: impl FnOnce(&str) -> Result<String, String>) -> Result<PathBuf, String> {
    let config = config_path();
    if !config_read_only(&config) && !overlay_holds(&config, "remote") {
        edit_config(edit)?;
        return Ok(config);
    }
    overlay::edit_remotes(&config, edit)
}

/// Whether `config` exists and can't be written, as a file Home Manager links into the Nix
/// store.
pub fn config_read_only(config: &Path) -> bool {
    std::fs::metadata(config).is_ok_and(|m| m.permissions().readonly())
}

/// Rewrites the config file with `edit` applied to its text (created from the default if
/// missing), atomically.
pub fn edit_config(edit: impl FnOnce(&str) -> Result<String, String>) -> Result<(), String> {
    let path = ensure_default_config().map_err(|e| e.to_string())?;
    let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let out = edit(&text)?;
    replace_file(&path, out.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))
}

/// Replaces the contents of `path` atomically, keeping what the user set up around it: a
/// symlink (a Home Manager or dotfiles link) stays a link and its target gets the new
/// contents, and the file keeps its permissions (a new file is private; modes on unix only).
pub fn replace_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let target = match std::fs::canonicalize(path) {
        Ok(t) => t,
        // A link to a file that doesn't exist yet: create that file, keep the link.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Follow the chain of links to the missing file at its end.
            let mut at = path.to_owned();
            for _ in 0..40 {
                match std::fs::symlink_metadata(&at) {
                    Ok(m) if m.file_type().is_symlink() => {
                        let link = std::fs::read_link(&at)?;
                        at = match at.parent() {
                            Some(dir) if link.is_relative() => dir.join(link),
                            _ => link,
                        };
                    }
                    _ => break,
                }
            }
            at
        }
        Err(e) => return Err(e),
    };
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(&target)
            .map(|m| m.permissions().mode() & 0o7777)
            .unwrap_or(0o600)
    };
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = target.with_file_name(format!(".{name}.tmp{}-{seq}", std::process::id()));
    // Only a file this call created is removed on failure.
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut f = options.open(&tmp)?;
    let result = (|| {
        f.write_all(contents)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        f.sync_all()?;
        std::fs::rename(&tmp, &target)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Validates `after`, an edit of the config text `before`: it must parse, and add no unknown
/// key (a typo in `thurm set`). Unknown keys `before` already had (settings of a newer build)
/// stay.
fn check_edit(before: &str, after: &str) -> Result<(), String> {
    let (_, new) = Config::parse_with_warnings(after)?;
    let old = Config::parse_with_warnings(before)
        .map(|(_, w)| w)
        .unwrap_or_default();
    match new.into_iter().find(|w| !old.contains(w)) {
        Some(w) => Err(w),
        None => Ok(()),
    }
}

fn check_range(key: &str, value: f64, lo: f64, hi: f64) -> Result<(), String> {
    if value.is_finite() && (lo..=hi).contains(&value) {
        Ok(())
    } else {
        Err(format!("{key} = {value} is out of range ({lo} to {hi})"))
    }
}

/// Commented default config written on first launch.
pub const DEFAULT_CONFIG_TOML: &str = include_str!("default_config.toml");

/// Settings every existing config gets once, in order, when a Thurm that has them first runs:
/// a feature that is on by default but sits turned off in config files written before it was.
/// Append only; the file records how many it has had in `config_version`, which the default
/// config sets to their number.
const MIGRATIONS: &[(&str, &str)] = &[
    ("window.pane_headers", "true"),
    ("window.auto_balance", "true"),
    ("window.material", "\"theme\""),
    (
        "notifications.working",
        "{ tab_indicator = true, notify = false, badge = false, sound = \"none\" }",
    ),
    (
        "notifications.waiting",
        "{ tab_indicator = true, notify = true, badge = true, sound = \"default\" }",
    ),
    (
        "notifications.blocked",
        "{ tab_indicator = true, notify = true, badge = true, sound = \"default\" }",
    ),
    (
        "notifications.finished",
        "{ tab_indicator = true, notify = true, badge = true, sound = \"default\" }",
    ),
    (
        "notifications.failed",
        "{ tab_indicator = true, notify = true, badge = true, sound = \"default\" }",
    ),
    (
        "notifications.idle",
        "{ tab_indicator = true, notify = false, badge = false, sound = \"none\" }",
    ),
];

/// Returns `text` with the migrations it has not had applied, and `config_version` raised to
/// match (inserted before the first table when missing); `None` when it is current.
fn migrate(text: &str) -> Result<Option<String>, String> {
    let from = Config::parse(text)?.config_version;
    if from >= MIGRATIONS.len() {
        return Ok(None);
    }
    // A row written for a state its legacy switch turns off starts off. The switches stay: rows
    // the file already has (or lacks) are left alone, and parsing lets a row beat its switch.
    let off = legacy_states_off(text);
    let out = MIGRATIONS
        .iter()
        .skip(from)
        .try_fold(text.to_owned(), |t, (key, value)| {
            let state = key.strip_prefix("notifications.");
            let value = match state {
                Some(s) if off.contains(&s) => {
                    value.replace("notify = true", "notify = false")
                }
                _ => value.to_string(),
            };
            with_setting(&t, key, &value)
        })?;
    let mut doc: toml_edit::DocumentMut = out.parse().map_err(|e| format!("{e}"))?;
    let version = toml_edit::value(MIGRATIONS.len() as i64);
    match doc.get_mut("config_version") {
        Some(item) => *item = version,
        None => {
            // Top-level keys print first: the file's opening comment, kept by the first table,
            // moves up above it.
            let mut opening = String::new();
            if let Some(t) = doc.iter_mut().find_map(|(_, item)| item.as_table_mut()) {
                let decor = t.decor_mut();
                opening = decor.prefix().and_then(|p| p.as_str()).unwrap_or("").to_owned();
                decor.set_prefix("\n");
            }
            doc.insert("config_version", version);
            if let Some((mut key, _)) = doc.get_key_value_mut("config_version") {
                key.leaf_decor_mut().set_prefix(opening);
            }
        }
    }
    let out = doc.to_string();
    check_edit(text, &out)?;
    Ok(Some(out))
}

/// Write the default config if none exists, else apply the [`MIGRATIONS`] it has not had yet.
/// Returns the path.
pub fn ensure_default_config() -> std::io::Result<PathBuf> {
    let path = config_path();
    if !path.exists() {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, DEFAULT_CONFIG_TOML)?;
    } else {
        migrate_config(&path);
    }
    Ok(path)
}

/// Applies the migrations `path` has not had. The version is in the file itself, so the
/// change and its record land in one atomic write. A config Thurm can't parse, or one that
/// is read-only (the user's, or a link into the Nix store), is left alone and tried again
/// on the next launch.
fn migrate_config(path: &Path) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    let Ok(Some(out)) = migrate(&text) else { return };
    if std::fs::metadata(path).is_ok_and(|m| !m.permissions().readonly()) {
        let _ = replace_file(path, out.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_directory_is_never_inside_the_state_directory() {
        let base = std::env::temp_dir().join(format!("thurm-keydir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("share/thurm")).unwrap();
        let base = std::fs::canonicalize(base).unwrap();
        let state = base.join("share/thurm");
        // XDG_STATE_HOME and XDG_DATA_HOME the same directory: the default gives way.
        assert_eq!(
            key_dir_outside(&state, None, state.join("keys")).unwrap(),
            base.join("share/thurm-keys")
        );
        // A state directory not made yet, under a symlinked parent: the path that was checked.
        std::os::unix::fs::symlink(base.join("share"), base.join("alias")).unwrap();
        let new_state = base.join("alias/new/state");
        assert_eq!(
            key_dir_outside(&new_state, None, base.join("share/new/state/k")).unwrap(),
            base.join("share/new/state-keys")
        );
        // A symlink into a directory of the state one, then `..`: the system follows the
        // symlink first, and so does the check.
        std::fs::create_dir_all(base.join("share/thurm/subdir")).unwrap();
        std::fs::create_dir_all(base.join("config")).unwrap();
        std::os::unix::fs::symlink(base.join("share/thurm/subdir"), base.join("config/link"))
            .unwrap();
        std::os::unix::fs::symlink("../share/thurm/subdir", base.join("config/rel")).unwrap();
        // A dangling symlink: where it leads is not known.
        std::os::unix::fs::symlink(base.join("nowhere"), base.join("config/dangling")).unwrap();
        // An override inside it, through an alias or `..`, is refused; one beside it is kept.
        for over in [
            "alias/thurm/keys",
            "share/thurm",
            "share/x/../thurm/keys",
            "config/link/../keys",
            "config/link/../../thurm/keys",
            "config/rel/../keys",
            "config/rel/../new/../keys",
            "config/dangling/../keys",
        ] {
            assert!(
                key_dir_outside(&state, Some(base.join(over)), base.join("d")).is_err(),
                "{over}"
            );
        }
        assert_eq!(
            key_dir_outside(&state, Some(base.join("share/thurm-k")), base.join("d")).unwrap(),
            base.join("share/thurm-k")
        );
        assert_eq!(
            key_dir_outside(
                &state,
                Some(base.join("config/link/../../k")),
                base.join("d")
            )
            .unwrap(),
            base.join("share/k")
        );
        assert_eq!(
            key_dir_outside(&state, None, base.join("d")).unwrap(),
            base.join("d")
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn the_key_directory_is_beside_the_state_directory() {
        for state in ["/srv/thurm/state", "/srv/thurm/state/", "/srv/thurm/state//", "/srv/thurm/./state/"] {
            assert_eq!(
                keys_beside(Path::new(state)),
                Path::new("/srv/thurm/state-keys"),
                "{state}"
            );
        }
    }

    #[test]
    fn an_unreadable_overlay_holds_nothing() {
        let dir = std::env::temp_dir().join(format!("thurm-overlay-holds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.toml");
        std::fs::write(&config, "").unwrap();
        let overlay = overlay::path_beside(&config);
        std::fs::write(&overlay, "[font]\nsize = 14.0\n").unwrap();
        assert!(overlay_holds(&config, "font.size"));
        std::fs::remove_file(&overlay).unwrap();
        std::fs::create_dir(&overlay).unwrap();
        assert!(!overlay_holds(&config, "font.size"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn retired_agents_panel_settings_load_quietly() {
        let (c, warnings) = Config::parse_with_warnings(
            "[window]\nsidebar_agents = true\nsidebar_agent_rows = 500\n",
        )
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let json = serde_json::to_value(&c.window).unwrap();
        assert!(json.get("sidebar_agents").is_none() && json.get("sidebar_agent_rows").is_none());
    }

    #[test]
    fn retired_scrollback_lines_loads_quietly() {
        let (_, warnings) =
            Config::parse_with_warnings("[session]\nscrollback_lines = 4000\n").unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn tailscale_control_and_plain_listen_parse() {
        let cfg = Config::parse(
            "[tailscale]\ncontrol_url = \"https://headscale.example.com\"\nplain_listen = \":7297\"\n",
        )
        .unwrap();
        assert_eq!(cfg.tailscale.control_url, "https://headscale.example.com");
        assert_eq!(cfg.tailscale.plain_listen, ":7297");
        let default = Config::parse("").unwrap().tailscale;
        assert!(default.control_url.is_empty() && default.plain_listen.is_empty());
        let shipped = Config::parse(DEFAULT_CONFIG_TOML).unwrap().tailscale;
        assert!(shipped.control_url.is_empty() && shipped.plain_listen.is_empty());
    }

    #[test]
    fn remotes_parse_and_validate() {
        let cfg = Config::parse(
            r#"
[[remote]]
name = "devbox"
host = "nkl@devbox"

[[remote]]
name = "mini"
host = "ssh://me@mini.local:2222"
socket = "/tmp/x.sock"
enabled = false
clipboard_read = "always"
"#,
        )
        .unwrap();
        assert_eq!(cfg.remote.len(), 2);
        let d = cfg.remote("devbox").unwrap();
        assert!(d.enabled && d.socket.is_none() && d.clipboard_read == ClipboardRead::Ask);
        let m = cfg.remote("mini").unwrap();
        assert!(!m.enabled && m.clipboard_read == ClipboardRead::Always);
        for bad in [
            "[[remote]]\nname = \"local\"\nhost = \"x\"",
            "[[remote]]\nname = \"a/b\"\nhost = \"x\"",
            "[[remote]]\nname = \"a\"\nhost = \"-oProxyCommand=x\"",
            "[[remote]]\nname = \"a\"\nhost = \"x\"\n[[remote]]\nname = \"a\"\nhost = \"y\"",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
        // An unknown key is ignored when loading, refused when Thurm writes the file.
        let typo = "[[remote]]\nname = \"a\"\nhost = \"x\"\nport = 1";
        assert_eq!(Config::parse_with_warnings(typo).unwrap().1.len(), 1);
        assert!(Config::parse_strict(typo).is_err());
        // Edits keep unknown keys the file already had, and refuse new ones.
        let newer = "[window]\nfuture_setting = true\n";
        let out = with_setting(newer, "font.size", "15.0").unwrap();
        assert!(out.contains("future_setting"));
        assert!(with_remote_setting(typo, "a", "enabled", "false").is_ok());
        assert!(with_setting(newer, "window.nope", "1").is_err());
    }

    #[test]
    fn remotes_added_and_removed_keeping_comments() {
        let text = "# my config\n[font]\nsize = 14.0 # big\n";
        let r = RemoteConfig {
            name: "devbox".into(),
            host: "devbox".into(),
            socket: None,
            enabled: true,
            clipboard_read: ClipboardRead::Ask,
            tailnet: None,
            forward_links: true,
            daemon_id: None,
            icon: None,
        };
        let added = with_remote_added(text, &r).unwrap();
        assert!(added.starts_with("# my config") && added.contains("# big"));
        assert_eq!(Config::parse(&added).unwrap().remote, vec![r.clone()]);
        assert!(with_remote_added(&added, &r).is_err(), "names are unique");
        let always = with_remote_setting(&added, "devbox", "clipboard_read", "\"always\"").unwrap();
        assert_eq!(
            Config::parse(&always).unwrap().remote[0].clipboard_read,
            ClipboardRead::Always
        );
        assert!(with_remote_setting(&added, "devbox", "clipboard_read", "\"maybe\"").is_err());
        let with_icon = with_remote_setting(&always, "devbox", "icon", "\"mac-studio\"").unwrap();
        assert_eq!(
            Config::parse(&with_icon).unwrap().remote[0].icon.as_deref(),
            Some("mac-studio")
        );
        let cleared = with_remote_setting(&with_icon, "devbox", "icon", "\"\"").unwrap();
        assert_eq!(Config::parse(&cleared).unwrap().remote[0].icon, None);
        assert!(!cleared.contains("icon"), "{cleared}");
        let removed = with_remote_removed(&cleared, "devbox").unwrap();
        assert!(Config::parse(&removed).unwrap().remote.is_empty());
        assert!(!removed.contains("[[remote]]"));
        assert!(with_remote_removed(&removed, "devbox").is_err());
    }

    #[test]
    fn tailnet_remotes_round_trip() {
        let r = RemoteConfig {
            name: "bastion".into(),
            host: "bastion".into(),
            socket: None,
            enabled: true,
            clipboard_read: ClipboardRead::Ask,
            tailnet: Some("wss://bastion.tail1234.ts.net/v1/connect".into()),
            forward_links: true,
            daemon_id: None,
            icon: Some("mac-mini".into()),
        };
        let added = with_remote_added("", &r).unwrap();
        assert!(added.contains("tailnet = \"wss://bastion.tail1234.ts.net/v1/connect\""));
        assert!(added.contains("icon = \"mac-mini\""));
        let (cfg, warnings) = Config::parse_with_warnings(&added).unwrap();
        assert_eq!(cfg.remote, vec![r]);
        assert!(warnings.is_empty(), "{warnings:?}");
        // Without it, an entry is the ssh remote it always was.
        let ssh = Config::parse("[[remote]]\nname = \"a\"\nhost = \"a\"\n").unwrap();
        assert_eq!(ssh.remote[0].tailnet, None);
        assert_eq!(ssh.remote[0].icon, None);
    }

    #[test]
    fn a_tailnet_only_remote_round_trips_without_a_host() {
        let r = RemoteConfig {
            name: "bastion".into(),
            host: String::new(),
            socket: None,
            enabled: true,
            clipboard_read: ClipboardRead::Ask,
            tailnet: Some("wss://bastion.tail2177a1.ts.net/v1/connect".into()),
            forward_links: true,
            daemon_id: Some("0123abcd".into()),
            icon: None,
        };
        let added = with_remote_added("", &r).unwrap();
        assert!(!added.contains("host"), "{added}");
        assert!(added.contains("daemon_id = \"0123abcd\""), "{added}");
        let (cfg, warnings) = Config::parse_with_warnings(&added).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.remote, vec![r.clone()]);
        assert_eq!(cfg.remote[0].ssh_target(), None);
        // An empty or blank host written by hand is no ssh target either.
        let blank = "[[remote]]\nname = \"b\"\nhost = \" \"\ntailnet = \"bastion\"\n";
        assert_eq!(Config::parse(blank).unwrap().remote[0].ssh_target(), None);
        // Given one later, it is an ssh host reached over the tailnet.
        let with_ssh = with_remote_setting(&added, "bastion", "host", "\"me@bastion\"").unwrap();
        let cfg = Config::parse(&with_ssh).unwrap();
        assert_eq!(cfg.remote[0].ssh_target(), Some("me@bastion"));
        assert_eq!(cfg.remote[0].tailnet, r.tailnet);
        // A new destination forgets the daemon recorded at the old one; the next connection
        // says which it is. Another setting, or the same destination again, keeps it.
        assert_eq!(cfg.remote[0].daemon_id, None);
        for (key, value) in [
            ("enabled", "false"),
            ("clipboard_read", "\"always\""),
            ("icon", "\"mac-studio\""),
            ("tailnet", "\"wss://bastion.tail2177a1.ts.net/v1/connect\""),
            ("host", "\"\""),
        ] {
            let kept = with_remote_setting(&added, "bastion", key, value).unwrap();
            let id = Config::parse(&kept).unwrap().remote[0].daemon_id.clone();
            assert_eq!(id.as_deref(), Some("0123abcd"), "{key}");
        }
        for (key, value) in [
            ("tailnet", "\"wss://other.tail2177a1.ts.net/v1/connect\""),
            ("socket", "\"/run/t.sock\""),
        ] {
            let moved = with_remote_setting(&added, "bastion", key, value).unwrap();
            assert_eq!(
                Config::parse(&moved).unwrap().remote[0].daemon_id,
                None,
                "{key}"
            );
        }
        // Neither an ssh target nor a tailnet address: nothing to reach it with.
        let e = Config::parse("[[remote]]\nname = \"c\"\n").unwrap_err();
        assert!(e.to_string().contains("needs a host"), "{e}");
        // Entries written before tailnet-only hosts and daemon identifiers read as they did.
        let old = "[[remote]]\nname = \"d\"\nhost = \"me@d\"\nsocket = \"/run/t.sock\"\n";
        let (cfg, warnings) = Config::parse_with_warnings(old).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let d = &cfg.remote[0];
        assert_eq!(d.ssh_target(), Some("me@d"));
        assert_eq!((d.tailnet.as_deref(), d.daemon_id.as_deref()), (None, None));
    }

    #[test]
    fn the_daemon_id_is_made_once_and_kept() {
        let dir = std::env::temp_dir().join(format!("thurm-did-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = daemon_id_in(&dir).unwrap();
        assert_eq!(first.len(), 32);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(daemon_id_in(&dir).unwrap(), first);
        // Of several made at once, every caller gets the one that was kept.
        let ids: Vec<String> = (0..8)
            .map(|_| {
                let d = dir.join("race");
                std::thread::spawn(move || daemon_id_in(&d).unwrap())
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect();
        assert!(ids.iter().all(|i| *i == ids[0]), "{ids:?}");
        assert_ne!(ids[0], first);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tailnet_addresses_parsed() {
        let url = |u: &str, tls: bool, host: &str, port: u16| TailnetTarget::Url {
            url: u.into(),
            tls,
            host: host.into(),
            port,
        };
        for (input, want) in [
            (
                "wss://bastion.tail1234.ts.net/v1/connect",
                url(
                    "wss://bastion.tail1234.ts.net/v1/connect",
                    true,
                    "bastion.tail1234.ts.net",
                    443,
                ),
            ),
            (
                "wss://bastion.tail1234.ts.net",
                url(
                    "wss://bastion.tail1234.ts.net/v1/connect",
                    true,
                    "bastion.tail1234.ts.net",
                    443,
                ),
            ),
            (
                "wss://bastion.tail1234.ts.net:8443/v1/connect",
                url(
                    "wss://bastion.tail1234.ts.net:8443/v1/connect",
                    true,
                    "bastion.tail1234.ts.net",
                    8443,
                ),
            ),
            (
                "ws://100.64.0.1:7297/v1/connect",
                url("ws://100.64.0.1:7297/v1/connect", false, "100.64.0.1", 7297),
            ),
            (
                "ws://[fd7a:115c:a1e0::1]:7297",
                url(
                    "ws://[fd7a:115c:a1e0::1]:7297/v1/connect",
                    false,
                    "fd7a:115c:a1e0::1",
                    7297,
                ),
            ),
            ("bastion", TailnetTarget::Name("bastion".into())),
            (
                "bastion.tail1234.ts.net.",
                TailnetTarget::Name("bastion.tail1234.ts.net".into()),
            ),
        ] {
            assert_eq!(parse_remote_tailnet(input), Ok(want), "{input}");
        }
        for bad in [
            "",
            "https://bastion.ts.net",
            "ws://100.64.0.1/v1/connect",
            "wss://bastion.ts.net/other",
            "wss://:443",
            "wss://bastion.ts.net:0",
            "wss://[bastion]oops/v1/connect",
            "ws://[fd7a:115c:a1e0::1]x:7297",
            "wss://me@bastion.ts.net",
            "bad name",
            "-bastion",
            "bastion/x",
        ] {
            assert!(parse_remote_tailnet(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn empty_is_default() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
    }

    #[test]
    fn update_settings() {
        assert_eq!(Config::default().updates.channel, UpdateChannel::Auto);
        let c =
            Config::parse("[updates]\nchannel = \"tip\"\ndownload_automatically = true").unwrap();
        assert_eq!(c.updates.channel, UpdateChannel::Tip);
        assert!(c.updates.check_automatically && c.updates.download_automatically);
        assert!(Config::parse("[updates]\nchannel = \"nightly\"").is_err());
        // The menu writes the channel into configs from before [updates] existed.
        let text = with_setting("[font]\nsize = 13\n", "updates.channel", "\"release\"").unwrap();
        assert_eq!(
            Config::parse(&text).unwrap().updates.channel,
            UpdateChannel::Release
        );
    }

    #[test]
    fn default_config_file_parses() {
        let c = Config::parse(DEFAULT_CONFIG_TOML).unwrap();
        assert_eq!(c.font.size, Config::default().font.size);
    }

    #[test]
    fn unconfigured_font_is_bundled_jetbrains_mono_at_16pt() {
        let c = Config::parse("").unwrap();
        assert_eq!(c.font.family, "JetBrains Mono");
        assert_eq!(c.font.size, 16.0);
        let bundled = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../macos/Resources/fonts/JetBrainsMono-Regular.ttf"
        );
        assert!(std::path::Path::new(bundled).exists(), "missing {bundled}");
    }

    #[test]
    fn overrides_and_features() {
        let c = Config::parse(
            r##"
            [font]
            family = "Fira Code"
            ligatures = false
            features = ["ss01"]
            [colors]
            theme = "tokyo-night"
            background = "#000000"
            palette = ["#111111"]
            [[agents.define]]
            kind = "claude"
            name = "Claude"
            processes = ["claude"]
            "##,
        )
        .unwrap();
        assert_eq!(c.font_features(), vec!["-calt", "-liga", "-dlig", "ss01"]);
        let t = c.theme_for(true);
        assert_eq!(t.background, 0);
        assert_eq!(t.palette[0], 0x111111);
        let defs = c.agent_defs();
        assert_eq!(defs.iter().filter(|d| d.kind == "claude").count(), 1);
        let claude = defs.iter().find(|d| d.kind == "claude").unwrap();
        assert_eq!(claude.name, "Claude");
        // Fields added later (`working_title`) default when a definition leaves them out.
        assert!(claude.working_title.is_empty());
        assert!(c.ui_json(true).contains("\"theme\""));
    }

    #[test]
    fn theme_spec_parsing() {
        let s = ThemeSpec::parse("light:catppuccin-latte, dark:catppuccin-mocha");
        assert!(s.follows_appearance());
        assert_eq!(s.name(false), "catppuccin-latte");
        assert_eq!(s.name(true), "catppuccin-mocha");
        assert_eq!(
            s.to_string(),
            "light:catppuccin-latte,dark:catppuccin-mocha"
        );
        let s = ThemeSpec::parse("nord");
        assert!(!s.follows_appearance());
        assert_eq!(s.to_string(), "nord");
        assert_eq!(ThemeSpec::parse("dark:nord").name(false), "nord");
        assert_eq!(ThemeSpec::parse("").name(true), DEFAULT_THEME);
        assert!(ThemeSpec::parse("light:nord,dark:thurm").validate().is_ok());
        assert!(ThemeSpec::parse("light:nord,dark:nope").validate().is_err());

        let c = Config::parse("[colors]\ntheme = \"light:thurm-light,dark:dracula\"").unwrap();
        assert_eq!(c.theme_for(false).name, "thurm-light");
        assert_eq!(c.theme_for(true).name, "dracula");
    }

    const OLD_CONFIG: &str = "# Mine.\n\n[window]\n# Headers.\npane_headers = false # off\n";

    #[test]
    fn migrations_turn_features_on_once() {
        let out = migrate(OLD_CONFIG).unwrap().unwrap();
        let cfg = Config::parse(&out).unwrap();
        assert!(cfg.window.pane_headers);
        assert_eq!(cfg.config_version, MIGRATIONS.len());
        assert!(out.starts_with("# Mine.\n"), "{out}");
        assert!(out.contains("# Headers.") && out.contains("# off"));

        // Turned off again after the migration: the user's choice stays.
        let off = with_setting(&out, "window.pane_headers", "false").unwrap();
        assert_eq!(migrate(&off).unwrap(), None);
    }

    #[test]
    fn auto_balance_comes_on_for_files_from_before_it() {
        let v1 = "config_version = 1\n\n[window]\npane_headers = true\n";
        let out = migrate(v1).unwrap().unwrap();
        assert!(Config::parse(&out).unwrap().window.auto_balance);
        let off = with_setting(&out, "window.auto_balance", "false").unwrap();
        assert_eq!(migrate(&off).unwrap(), None);
        assert!(!Config::parse(&off).unwrap().window.auto_balance);
    }

    #[test]
    fn read_only_configs_are_left_for_later() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("thurm-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, OLD_CONFIG).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        migrate_config(&path);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), OLD_CONFIG);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        migrate_config(&path);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(Config::parse(&text).unwrap().window.pane_headers);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn animation_speed_reads_its_earlier_names() {
        for (value, speed) in [
            ("\"slower\"", AnimationSpeed::Slower),
            ("\"fast\"", AnimationSpeed::Slow),
            ("\"faster\"", AnimationSpeed::Normal),
        ] {
            let out = with_setting(DEFAULT_CONFIG_TOML, "window.animation_speed", value).unwrap();
            assert_eq!(Config::parse(&out).unwrap().window.animation_speed, speed);
        }
    }

    #[test]
    fn window_material_is_one_of_four() {
        let out = with_setting(DEFAULT_CONFIG_TOML, "window.material", "\"modern\"").unwrap();
        assert_eq!(Config::parse(&out).unwrap().window.material, WindowMaterial::Modern);
        assert!(with_setting(&out, "window.material", "\"glass\"").is_err());
    }

    #[test]
    fn migrations_apply_to_the_default_config() {
        // A new config is current, and every migration matches the shipped default.
        assert_eq!(Config::parse_strict(DEFAULT_CONFIG_TOML).unwrap().config_version, MIGRATIONS.len());
        assert_eq!(migrate(DEFAULT_CONFIG_TOML).unwrap(), None);
        let all = MIGRATIONS
            .iter()
            .try_fold(DEFAULT_CONFIG_TOML.to_owned(), |t, (k, v)| with_setting(&t, k, v))
            .unwrap();
        assert_eq!(all, DEFAULT_CONFIG_TOML);
    }

    #[test]
    fn a_settings_overlay_that_fails_to_load_turns_program_resume_off() {
        let dir = std::env::temp_dir().join(format!("thurm-overlay-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[session]\nresume_programs = \"all\"\n").unwrap();
        let overlay = overlay::path_beside(&path);
        let load = || Config::load_with_warnings_from(&path).unwrap();
        let mode = || load().0.session.resume_programs;
        assert_eq!(mode(), ResumeProgramsMode::All);
        // Read and applied: its value holds.
        std::fs::write(&overlay, "[session]\nresume_programs = \"rules\"\n").unwrap();
        assert_eq!(mode(), ResumeProgramsMode::Rules);
        // A setting of something else left out: the base's value holds.
        std::fs::write(&overlay, "[font]\nsize = \"big\"\n").unwrap();
        assert_eq!(mode(), ResumeProgramsMode::All);
        // Not parsed, a resume setting left out, or not readable: off, with a warning.
        for text in [
            "[session\nresume_programs = \"off\"",
            "[session]\nresume_programs = \"of\"\n",
        ] {
            std::fs::write(&overlay, text).unwrap();
            let (cfg, warnings) = load();
            assert_eq!(
                cfg.session.resume_programs,
                ResumeProgramsMode::Off,
                "{text}"
            );
            assert!(
                warnings.iter().any(|w| w.contains("program resume is off")),
                "{warnings:?}"
            );
            // Other settings still come from the base.
            assert_eq!(cfg.font.size, Config::default().font.size);
        }
        std::fs::remove_file(&overlay).unwrap();
        std::fs::create_dir(&overlay).unwrap();
        assert_eq!(mode(), ResumeProgramsMode::Off);
        // A symlink to a file that is not there (yet): not the same as no overlay.
        std::fs::remove_dir(&overlay).unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere.toml"), &overlay).unwrap();
        let (cfg, warnings) = load();
        assert_eq!(cfg.session.resume_programs, ResumeProgramsMode::Off);
        assert!(
            warnings.iter().any(|w| w.contains("program resume is off")),
            "{warnings:?}"
        );
        // No overlay at all: the base's value.
        std::fs::remove_file(&overlay).unwrap();
        assert_eq!(mode(), ResumeProgramsMode::All);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_theme_overrides_the_file() {
        let dir = std::env::temp_dir().join(format!("thurm-session-theme-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[colors]\ntheme = \"nord\"").unwrap();
        let theme = |dark| {
            let (cfg, _) = Config::load_with_warnings_from(&path).unwrap();
            cfg.theme_for(dark).name
        };

        set_session_theme(Some(&ThemeSpec::parse("light:thurm-light,dark:dracula")));
        let (dark, light) = (theme(true), theme(false));
        set_session_theme(None);
        assert_eq!((dark.as_str(), light.as_str()), ("dracula", "thurm-light"));
        assert_eq!(theme(true), "nord");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn settings_written_and_validated() {
        let out = with_setting(DEFAULT_CONFIG_TOML, "window.tab_style", "\"native\"").unwrap();
        assert_eq!(
            Config::parse(&out).unwrap().window.tab_style,
            TabStyle::Native
        );
        assert!(out.contains("# Tabs:"), "comments kept");
        let out = with_setting(&out, "window.sidebar_width", "300.0").unwrap();
        assert_eq!(Config::parse(&out).unwrap().window.sidebar_width, 300.0);
        let window = Config::parse(&out).unwrap().window;
        assert!(window.sidebar_group_by_repo, "grouped by default");
        assert!(
            !window.sidebar_all_workspaces && !window.sidebar_active_only && !window.sidebar_compact,
            "opt-in"
        );
        let out = with_setting(&out, "window.sidebar_group_by_repo", "false").unwrap();
        let out = with_setting(&out, "window.sidebar_all_workspaces", "true").unwrap();
        let out = with_setting(&out, "window.sidebar_active_only", "true").unwrap();
        let out = with_setting(&out, "window.sidebar_compact", "true").unwrap();
        let window = Config::parse(&out).unwrap().window;
        assert!(!window.sidebar_group_by_repo);
        assert!(window.sidebar_all_workspaces && window.sidebar_active_only && window.sidebar_compact);
        assert!(
            !window.sidebar_by_host && window.sidebar_host.is_empty(),
            "opt-in"
        );
        let out = with_setting(&out, "window.sidebar_by_host", "true").unwrap();
        let out = with_setting(&out, "window.sidebar_host", "\"devbox\"").unwrap();
        let window = Config::parse(&out).unwrap().window;
        assert!(window.sidebar_by_host);
        assert_eq!(window.sidebar_host, "devbox");
        // As the Mac app escapes a host name (`SessionManager.tomlString`).
        let out = with_setting(&out, "window.sidebar_host", r#""dev\"box\\x\u0001""#).unwrap();
        let window = Config::parse(&out).unwrap().window;
        assert_eq!(window.sidebar_host, "dev\"box\\x\u{1}");
        let window = Config::parse(&out).unwrap().window;
        assert!(!window.sidebar_usage_claude && !window.sidebar_usage_codex, "opt-in");
        let out = with_setting(&out, "window.sidebar_usage_codex", "true").unwrap();
        let window = Config::parse(&out).unwrap().window;
        assert!(!window.sidebar_usage_claude && window.sidebar_usage_codex);
        assert!(with_setting(&out, "window.tab_style", "\"diagonal\"").is_err());
        assert!(with_setting(&out, "window.nope", "1").is_err());
        assert!(with_setting(&out, "tab_style", "1").is_err());
        assert_eq!(value_literal("sidebar"), "\"sidebar\"");
        assert_eq!(value_literal("300.0"), "300.0");
        assert_eq!(value_literal("true"), "true");
    }

    #[test]
    fn themes_classified() {
        let list = theme_list();
        let dark = |n: &str| list.iter().find(|t| t.name == n).unwrap().dark;
        assert!(dark("thurm") && dark("catppuccin-mocha") && dark("solarized-dark"));
        assert!(!dark("thurm-light") && !dark("catppuccin-latte"));
    }

    #[test]
    fn theme_written_preserving_comments() {
        let spec = ThemeSpec::single("nord");
        let out = with_theme(DEFAULT_CONFIG_TOML, &spec).unwrap();
        assert!(out.contains("# Built-in: thurm"));
        assert_eq!(
            Config::parse(&out).unwrap().colors.theme.as_deref(),
            Some("nord")
        );

        let out = with_theme("[font]\nsize = 14.0\n", &ThemeSpec::parse("light:a,dark:b")).unwrap();
        assert!(out.contains("size = 14.0"));
        assert_eq!(
            Config::parse(&out).unwrap().colors.theme.as_deref(),
            Some("light:a,dark:b")
        );
        let out = with_theme(&out, &spec).unwrap();
        assert_eq!(out.matches("theme =").count(), 1);
    }

    #[test]
    fn ai_is_opt_in() {
        let c = Config::default();
        assert!(!c.ai.titles() && !c.ai.status() && !c.ai.notifications() && !c.ai.explain());
        let c = Config::parse("[ai]\nenabled = true\nstatus = false").unwrap();
        assert!(c.ai.titles() && !c.ai.status() && c.ai.notifications() && c.ai.explain());
        let c = Config::parse(DEFAULT_CONFIG_TOML).unwrap();
        assert!(!c.ai.enabled);
    }

    #[test]
    fn quick_terminal_settings() {
        let c = Config::default().quick_terminal;
        assert!(c.hotkey.is_empty() && c.autohide);
        assert_eq!(c.position, QuickTerminalPosition::Top);
        let c = Config::parse(
            "[quick_terminal]\nhotkey = \"ctrl+grave\"\nposition = \"bottom\"\nscreen = \"main\"",
        )
        .unwrap()
        .quick_terminal;
        assert_eq!(c.hotkey, "ctrl+grave");
        assert_eq!(c.position, QuickTerminalPosition::Bottom);
        assert_eq!(c.screen, QuickTerminalScreen::Main);
        assert_eq!(c.opacity, None);
        let c = Config::parse("[quick_terminal]\nopacity = 0.85").unwrap();
        assert_eq!(c.quick_terminal.opacity, Some(0.85));
        assert!(Config::parse("[quick_terminal]\nposition = \"diagonal\"").is_err());
        let c = Config::parse(DEFAULT_CONFIG_TOML).unwrap();
        assert_eq!(c.quick_terminal, QuickTerminalConfig::default());
    }

    #[test]
    fn unknown_keys_are_ignored_with_a_warning() {
        let (c, warnings) = Config::parse_with_warnings(
            "[font]\nfamliy = \"x\"\nsize = 15.0\n[window]\nfuture_setting = true\n\
             [[remote]]\nname = \"box\"\nhost = \"box\"\ntypo = 1\n",
        )
        .unwrap();
        // The rest of the file still applies, remotes included.
        assert_eq!(c.font.size, 15.0);
        assert_eq!(c.remote.len(), 1);
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(
            warnings.iter().any(|w| w.contains("font.famliy")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("window.future_setting")),
            "{warnings:?}"
        );
        assert!(Config::parse_with_warnings("").unwrap().1.is_empty());
    }

    #[test]
    fn commands_and_event_hooks() {
        let c = Config::parse(
            r#"
            [[commands]]
            name = "Dev layout"
            exec = ["~/bin/dev-layout", "main"]
            key = "cmd+shift+l"

            [[on]]
            event = "agent_finished"
            exec = ["notify-done"]

            [[on]]
            event = "command_finished"
            exec = ["log-command"]
            min_secs = 30
            "#,
        )
        .unwrap();
        let dev = c.command("Dev layout").unwrap();
        assert_eq!(dev.exec, ["~/bin/dev-layout", "main"]);
        assert_eq!(dev.key, "cmd+shift+l");
        assert!(c.command("Other").is_none());
        let finished: Vec<_> = c.hooks(HookEvent::Agent(NoticeState::Finished)).collect();
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].exec, ["notify-done"]);
        let commands: Vec<_> = c.hooks(HookEvent::CommandFinished).collect();
        assert_eq!(commands[0].min_secs, 30);
        assert_eq!(c.hooks(HookEvent::PaneExited).count(), 0);
        for e in HookEvent::ALL {
            assert_eq!(HookEvent::parse(e.name()), Some(e));
        }
    }

    #[test]
    fn unusable_commands_and_hooks_are_dropped_with_a_warning() {
        let (c, warnings) = Config::parse_with_warnings(
            r#"
            [[commands]]
            name = "Good"
            exec = ["true"]
            [[commands]]
            name = "Good"
            exec = ["false"]
            [[commands]]
            name = "No exec"
            [[on]]
            event = "agent_teleported"
            exec = ["true"]
            [[on]]
            event = "pane_exited"
            exec = []
            [[on]]
            event = "pane_exited"
            exec = ["true"]
            [font]
            size = 15.0
            "#,
        )
        .unwrap();
        assert_eq!(c.font.size, 15.0);
        assert_eq!(c.commands.len(), 1);
        assert_eq!(c.command("Good").unwrap().exec, ["true"]);
        assert_eq!(c.on.len(), 1);
        assert_eq!(warnings.len(), 4, "{warnings:?}");
        assert!(
            warnings.iter().any(|w| w.contains("agent_teleported")),
            "{warnings:?}"
        );
    }

    #[test]
    fn numbers_out_of_range_are_rejected() {
        for bad in [
            "[font]\nletter_spacing = 1e30",
            "[font]\nsize = 5000.0",
            "[font]\nsize = nan",
            "[font]\nline_height = inf",
            "[window]\nopacity = 2.0",
            "[window]\npadding_x = -1.0",
            "[window]\ncolumns = 60000",
            "[cursor]\nthickness = 100.0",
            "[terminal]\nscroll_multiplier = 0.0",
            "[quick_terminal]\nsize = 3.0",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
        // `thurm set` refuses them rather than saving a config that breaks every launch.
        assert!(with_setting("", "font.letter_spacing", "1e30").is_err());
        assert!(Config::parse("[font]\nsize = 14.0\nletter_spacing = -1.0").is_ok());
    }

    #[test]
    fn value_literals_are_valid_toml() {
        for v in [
            "plain",
            "tab\there",
            "esc\u{1b}[31m",
            "quote\"and\\slash",
            "snow ☃",
        ] {
            let lit = value_literal(v);
            let parsed: toml_edit::Value = lit.parse().unwrap_or_else(|e| panic!("{lit}: {e}"));
            assert_eq!(parsed.as_str(), Some(v), "{lit}");
        }
        assert_eq!(value_literal("true"), "true");
        assert_eq!(value_literal("240.0"), "240.0");
    }

    #[test]
    fn replacing_a_file_keeps_links_and_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("thurm-replace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("dotfiles")).unwrap();
        let real = dir.join("dotfiles/config.toml");
        std::fs::write(&real, "old").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
        let link = dir.join("config.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        replace_file(&link, b"new").unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "new");
        let mode = std::fs::metadata(&real).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
        // A link to a file not created yet stays a link.
        let dangling = dir.join("dangling.toml");
        std::os::unix::fs::symlink("dotfiles/later.toml", &dangling).unwrap();
        replace_file(&dangling, b"x").unwrap();
        assert!(
            std::fs::symlink_metadata(&dangling)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("dotfiles/later.toml")).unwrap(),
            "x"
        );
        // And a chain of links ending at a missing file.
        std::os::unix::fs::symlink("hop.toml", dir.join("chain.toml")).unwrap();
        std::os::unix::fs::symlink("dotfiles/end.toml", dir.join("hop.toml")).unwrap();
        replace_file(&dir.join("chain.toml"), b"y").unwrap();
        for l in ["chain.toml", "hop.toml"] {
            assert!(
                std::fs::symlink_metadata(dir.join(l))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
        assert_eq!(
            std::fs::read_to_string(dir.join("dotfiles/end.toml")).unwrap(),
            "y"
        );
        // Someone else's leftover temporary file is not deleted.
        let leftover = dir.join(format!("dotfiles/.config.toml.tmp{}", std::process::id()));
        std::fs::write(&leftover, "keep").unwrap();
        replace_file(&link, b"newer").unwrap();
        assert_eq!(std::fs::read_to_string(&leftover).unwrap(), "keep");
        // A new file is private.
        let fresh = dir.join("fresh.json");
        replace_file(&fresh, b"{}").unwrap();
        let mode = std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn example_config_matches_the_defaults() {
        let text = include_str!("../../../config.example.toml");
        let (c, warnings) = Config::parse_with_warnings(text).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        // Copied, it is current: no migration changes what its user set.
        assert_eq!(c.config_version, MIGRATIONS.len());
        assert_eq!(Config { config_version: 0, ..c }, Config::default());
    }

    #[test]
    fn agent_status_maps_to_a_notice_state() {
        use AgentStatus::*;
        assert_eq!(NoticeState::of(NeedsInput, false), NoticeState::Waiting);
        assert_eq!(NoticeState::of(NeedsInput, true), NoticeState::Blocked);
        assert_eq!(NoticeState::of(Done, false), NoticeState::Finished);
        assert_eq!(NoticeState::of(Error, true), NoticeState::Failed);
        assert_eq!(NoticeState::of(Working, false), NoticeState::Working);
        assert_eq!(NoticeState::of(Idle, false), NoticeState::Idle);
    }

    #[test]
    fn default_matrix_keeps_the_notifications_that_were_always_on() {
        let n = NotificationConfig::default();
        let alert = StateNotice {
            tab_indicator: true,
            notify: true,
            badge: true,
            sound: "default".into(),
        };
        let quiet = StateNotice {
            tab_indicator: true,
            notify: false,
            badge: false,
            sound: "none".into(),
        };
        assert_eq!(n.notice(NoticeState::Waiting), &alert);
        assert_eq!(n.notice(NoticeState::Blocked), &alert);
        assert_eq!(n.notice(NoticeState::Finished), &alert);
        assert_eq!(n.notice(NoticeState::Failed), &alert);
        assert_eq!(n.notice(NoticeState::Working), &quiet);
        assert_eq!(n.notice(NoticeState::Idle), &quiet);
    }

    #[test]
    fn notice_states_parse_as_tables() {
        let cfg = Config::parse(
            "[notifications]\nworking = { tab_indicator = false, notify = true, badge = true, sound = \"Glass\" }\n",
        )
        .unwrap();
        let n = &cfg.notifications;
        let working = StateNotice {
            tab_indicator: false,
            notify: true,
            badge: true,
            sound: "Glass".into(),
        };
        assert_eq!(n.notice(NoticeState::Working), &working);
        assert_eq!(n.notice(NoticeState::Waiting), &NotificationConfig::default().waiting);
        assert!(Config::parse("[notifications]\nwaiting = { notify = \"yes\" }\n").is_err());
    }

    #[test]
    fn replaced_notification_keys_still_turn_their_states_off() {
        let text = "[notifications]\nagent_needs_input = false\nagent_done = false\n";
        let (cfg, warnings) = Config::parse_with_warnings(text).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let n = &cfg.notifications;
        let replaced = [
            NoticeState::Waiting,
            NoticeState::Blocked,
            NoticeState::Finished,
            NoticeState::Failed,
        ];
        for state in replaced {
            assert!(!n.notice(state).notify, "{state:?}");
            assert!(n.notice(state).badge, "{state:?}");
        }
        // `true` changes nothing.
        let (cfg, _) = Config::parse_with_warnings("[notifications]\nagent_done = true\n").unwrap();
        assert_eq!(cfg.notifications.finished, NotificationConfig::default().finished);
    }

    #[test]
    fn explicit_rows_beat_replaced_switches() {
        let text = "[notifications]\nagent_needs_input = false\n\
            waiting = { tab_indicator = true, notify = true, badge = true, sound = \"default\" }\n";
        let (cfg, warnings) = Config::parse_with_warnings(text).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(cfg.notifications.notice(NoticeState::Waiting).notify);
        assert!(!cfg.notifications.notice(NoticeState::Blocked).notify);
    }

    #[test]
    fn migration_leaves_existing_rows_and_switches_alone() {
        let at = MIGRATIONS
            .iter()
            .position(|(key, _)| *key == "notifications.finished")
            .unwrap();
        // `waiting` was written earlier and turned on by hand; `blocked`'s row was removed.
        let old = format!(
            "config_version = {at}\n\n[notifications]\nagent_needs_input = false\nagent_done = false\n\
             waiting = {{ tab_indicator = true, notify = true, badge = true, sound = \"default\" }}\n"
        );
        let out = migrate(&old).unwrap().unwrap();
        assert!(
            out.contains("agent_needs_input = false") && out.contains("agent_done = false"),
            "{out}"
        );
        let (cfg, warnings) = Config::parse_with_warnings(&out).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let n = &cfg.notifications;
        assert!(n.waiting.notify);
        assert!(!n.blocked.notify);
        assert!(!n.finished.notify && !n.failed.notify);
    }

    #[test]
    fn migration_keeps_replaced_switches_off() {
        let text = "[notifications]\nagent_needs_input = false\nagent_done = false\n";
        let out = migrate(text).unwrap().unwrap();
        let (cfg, warnings) = Config::parse_with_warnings(&out).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let n = &cfg.notifications;
        let replaced = [
            NoticeState::Waiting,
            NoticeState::Blocked,
            NoticeState::Finished,
            NoticeState::Failed,
        ];
        for state in replaced {
            assert!(!n.notice(state).notify, "{state:?}");
            assert!(n.notice(state).badge, "{state:?}");
        }
        assert!(!n.notice(NoticeState::Idle).notify);
        assert_eq!(cfg.config_version, MIGRATIONS.len());
    }

    #[test]
    fn socket_directories_must_be_private() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("thurm-sockdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let fresh = base.join("fresh");
        ensure_private_dir(&fresh).unwrap();
        assert_eq!(
            std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            0o700
        );
        // Someone else's (here: too open) directory is refused, not chmodded.
        let open = base.join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(ensure_private_dir(&open).is_err());
        assert_eq!(
            std::fs::metadata(&open).unwrap().permissions().mode() & 0o777,
            0o777
        );
        // A symlink to a private directory is refused too.
        let link = base.join("link");
        std::os::unix::fs::symlink(&fresh, &link).unwrap();
        assert!(!private_dir_ok(&link));
        assert!(ensure_private_dir(&link).is_err());
        let _ = std::fs::remove_dir_all(base);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sessions_without_xdg_runtime_dir_find_the_same_socket() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("thurm-rundir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let run = base.join("run");
        ensure_private_dir(&run).unwrap();
        // A logind session sets XDG_RUNTIME_DIR to /run/user/<uid>; Tailscale SSH may not.
        assert_eq!(socket_dir_for(None, &run), socket_dir_for(Some(&run), &run));
        // No usable runtime directory: the private one in /tmp.
        assert_eq!(socket_dir_for(None, &base.join("missing")), legacy_socket_dir());
        std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(socket_dir_for(None, &run), legacy_socket_dir());
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn a_daemon_on_the_legacy_socket_is_used_until_it_exits() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        let base = std::env::temp_dir().join(format!("thurm-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let (new_dir, old_dir) = (base.join("n"), base.join("o"));
        ensure_private_dir(&new_dir).unwrap();
        ensure_private_dir(&old_dir).unwrap();
        let (preferred, legacy) = (new_dir.join("d.sock"), old_dir.join("d.sock"));
        // Nothing answers anywhere: the preferred socket, where a daemon will start.
        assert_eq!(live_socket(preferred.clone(), legacy.clone()), preferred);
        let old = UnixListener::bind(&legacy).unwrap();
        assert_eq!(live_socket(preferred.clone(), legacy.clone()), legacy);
        // Not in a private directory: someone else's socket, never used.
        std::fs::set_permissions(&old_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(live_socket(preferred.clone(), legacy.clone()), preferred);
        std::fs::set_permissions(&old_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        // Once a daemon answers on the preferred socket, it wins.
        let _new = UnixListener::bind(&preferred).unwrap();
        assert_eq!(live_socket(preferred.clone(), legacy.clone()), preferred);
        drop(old);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn default_socket_is_private_and_short() {
        let dir = default_socket_dir();
        assert!(dir.is_absolute());
        // sun_path is 104 bytes on macOS.
        assert!(
            dir.join("thurmd.sock").as_os_str().len() < 100,
            "{}",
            dir.display()
        );
        #[cfg(target_os = "macos")]
        assert!(!dir.starts_with("/tmp"), "{}", dir.display());
    }

    /// The dev-server example's settings, copied as they are into config.toml, load.
    #[test]
    fn the_dev_server_example_settings_load() {
        let example = include_str!("../../../examples/plugins/dev-server/init.lua");
        let toml: String = example
            .lines()
            .skip_while(|l| l.trim() != "--   [plugins.settings]")
            .take_while(|l| l.starts_with("--   "))
            .map(|l| format!("{}\n", &l[5..]))
            .collect();
        assert!(toml.starts_with("[plugins.settings]"), "{toml}");
        let cfg = Config::parse_strict(&toml).unwrap();
        let s = &cfg.plugins.settings["dev-server"];
        assert!(s.get("commands").is_some(), "{s}");
        assert!(s.get("retry_seconds").is_some(), "{s}");
    }

    #[test]
    fn colors() {
        assert_eq!(parse_color("#ff8800"), Some(0xff8800));
        assert_eq!(parse_color("0x0a0b0c"), Some(0x0a0b0c));
        assert_eq!(parse_color("#fff"), Some(0xffffff));
        assert_eq!(parse_color("nope"), None);
    }

    #[test]
    fn write_theme_quotes_numeric_and_boolean_like_names() {
        struct ConfigDirGuard(Option<std::ffi::OsString>);
        impl Drop for ConfigDirGuard {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(prev) => std::env::set_var("THURM_CONFIG_DIR", prev),
                        None => std::env::remove_var("THURM_CONFIG_DIR"),
                    }
                }
            }
        }
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _lock = ENV_LOCK.lock().unwrap();
        let dir = std::env::temp_dir().join(format!("thurm-write-theme-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _guard = ConfigDirGuard(std::env::var_os("THURM_CONFIG_DIR"));
        unsafe {
            std::env::set_var("THURM_CONFIG_DIR", &dir);
        }

        for raw in ["true", "false", "1984", "light:true,dark:1984"] {
            let spec = ThemeSpec::parse(raw);
            write_theme(&spec).unwrap();
            let cfg = Config::load().unwrap();
            assert_eq!(cfg.colors.theme.as_deref(), Some(raw), "raw={raw}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
