//! The options the settings window shows: every option of the config file with its type, range
//! or choices, label and the comment above it in `default_config.toml`. The window reads
//! [`view`] and writes single values with [`set`], which go to the settings overlay.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::{Value as Json, json};
use toml::{Table, Value};

use crate::{
    Config, DEFAULT_CONFIG_TOML, DEFAULT_THEME, ThemeSpec, config_path, overlay, parse_color,
};

/// What a setting holds, which decides its control.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Bool,
    /// A whole number, within the bounds when given.
    Int(Option<(f64, f64)>),
    /// A number, within the bounds when given.
    Float(Option<(f64, f64)>),
    Text,
    /// A font family or a face name.
    Font,
    /// A face of the font family, by its style name.
    FontStyle,
    /// `#rrggbb`; unset means the theme's.
    Color,
    /// A theme name, or `light:NAME,dark:NAME`.
    Theme,
    /// Strings, typed comma-separated.
    List,
    /// One of these words.
    Enum(&'static [&'static str]),
    /// A table or a list of tables: shown read-only, edited in the file.
    Table,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Bool => "bool",
            Kind::Int(_) => "int",
            Kind::Float(_) => "float",
            Kind::Text => "text",
            Kind::Font => "font",
            Kind::FontStyle => "font_style",
            Kind::Color => "color",
            Kind::Theme => "theme",
            Kind::List => "list",
            Kind::Enum(_) => "enum",
            Kind::Table => "table",
        }
    }
}

/// One option of the config file.
#[derive(Clone, Debug)]
pub struct Setting {
    pub key: String,
    pub label: String,
    pub kind: Kind,
}

/// The sections of the window, in order: `(id, label)`.
const SECTIONS: &[(&str, &str)] = &[
    ("appearance", "Appearance"),
    ("font", "Font"),
    ("window", "Window"),
    ("terminal", "Terminal"),
    ("session", "Session"),
    ("security", "Security"),
    ("notifications", "Notifications"),
    ("agents", "Agents"),
    ("ai", "AI"),
    ("programs", "Programs"),
    ("plugins", "Plugins"),
    ("updates", "Updates"),
    ("quick_terminal", "Quick Terminal"),
    ("keys", "Keys"),
    ("remotes", "Remotes"),
];

const NOTICE_STATES: &[(&str, &str)] = &[
    ("working", "Working"),
    ("waiting", "Waiting"),
    ("blocked", "Blocked"),
    ("finished", "Finished"),
    ("failed", "Failed"),
    ("idle", "Idle"),
];

const NOTICE_FIELDS: &[(&str, &str, Kind)] = &[
    ("tab_indicator", "Tab indicator", Kind::Bool),
    ("notify", "Notify", Kind::Bool),
    ("badge", "Badge", Kind::Bool),
    ("sound", "Sound", Kind::Text),
];

const WINDOW_MATERIAL: &[&str] = &["theme", "system", "blend", "modern"];
const PADDING_EXTEND: &[&str] = &["off", "automatic", "always"];
const OPTION_AS_ALT: &[&str] = &["none", "left", "right", "both", "automatic"];
const PANE_HEADERS: &[&str] = &["always", "hover", "hidden"];
const TOOLBAR_VISIBILITY: &[&str] = &["always", "hover", "hidden"];
const TERMINAL_ANCHOR: &[&str] = &["top", "bottom"];
const COMMAND_BLOCKS_GUTTER: &[&str] = &["quiet", "always", "off"];
const COMMAND_BLOCKS_STICKY_HEADER: &[&str] = &["scrollback", "always", "off"];
const TAB_STYLE: &[&str] = &["native", "sidebar"];
const ANIMATION_SPEED: &[&str] = &["normal", "slow", "slower"];
const CURSOR_STYLE: &[&str] = &["block", "beam", "underline"];
const CURSOR_SHADER: &[&str] = &[
    "none",
    "warp",
    "sweep",
    "comet",
    "blaze",
    "blaze_tapered",
    "blaze_no_trail",
    "rainbow",
    "gradient",
    "frozen",
];
const OSC52: &[&str] = &["disabled", "copy", "paste", "copy-paste"];
const QUIT: &[&str] = &["detach", "terminate"];
const APP_ICON_VISIBILITY: &[&str] = &["dock_only", "dock_and_menu_bar", "menu_bar_only"];
const CUSTOM_URL_SCHEMES: &[&str] = &["ask", "always", "never"];
const RESUME_PROGRAMS: &[&str] = &["off", "rules", "all"];
const AGENT_DEFAULT_VIEW: &[&str] = &["terminal", "chat"];
const POLICY_DEFAULT: &[&str] = &["ask", "escalate", "deny"];
const UPDATE_CHANNEL: &[&str] = &["auto", "release", "tip"];
const QUICK_POSITION: &[&str] = &["top", "bottom", "left", "right", "center"];
const QUICK_SCREEN: &[&str] = &["mouse", "main"];
const SSH_AGENT: &[&str] = &[
    "system",
    "1password",
    "secretive",
    "bitwarden",
    "yubikey_agent",
    "gpg_agent",
    "custom",
];

/// Every option, in the order the window shows them. The notification matrix follows
/// `notifications.bell_badge`.
const OPTIONS: &[(&str, &str, Kind)] = &[
    ("font.family", "Family", Kind::Font),
    ("font.style", "Style", Kind::FontStyle),
    ("font.size", "Size", Kind::Float(Some((4.0, 200.0)))),
    ("font.ligatures", "Ligatures", Kind::Bool),
    ("font.features", "OpenType features", Kind::List),
    (
        "font.line_height",
        "Line height",
        Kind::Float(Some((0.5, 4.0))),
    ),
    (
        "font.letter_spacing",
        "Letter spacing",
        Kind::Float(Some((-20.0, 100.0))),
    ),
    ("font.family_bold", "Bold face", Kind::Font),
    ("font.family_italic", "Italic face", Kind::Font),
    ("font.family_bold_italic", "Bold italic face", Kind::Font),
    ("font.thicken", "Thicken strokes", Kind::Bool),
    (
        "font.thicken_strength",
        "Thickening",
        Kind::Int(Some((0.0, 255.0))),
    ),
    ("font.fallback", "Fallback families", Kind::List),
    ("font.nerd_font_symbols", "Nerd Font symbols", Kind::Bool),
    (
        "window.padding_x",
        "Horizontal padding",
        Kind::Float(Some((0.0, 200.0))),
    ),
    (
        "window.padding_y",
        "Vertical padding",
        Kind::Float(Some((0.0, 200.0))),
    ),
    (
        "window.padding_extend",
        "Extend padding colors",
        Kind::Enum(PADDING_EXTEND),
    ),
    (
        "window.program_header_color",
        "Tint pane headers from program",
        Kind::Bool,
    ),
    ("window.opacity", "Opacity", Kind::Float(Some((0.0, 1.0)))),
    (
        "window.blur",
        "Background blur",
        Kind::Int(Some((0.0, 100.0))),
    ),
    ("window.material", "Material", Kind::Enum(WINDOW_MATERIAL)),
    (
        "window.option_as_alt",
        "Option as Alt",
        Kind::Enum(OPTION_AS_ALT),
    ),
    ("window.columns", "Columns", Kind::Int(Some((1.0, 1000.0)))),
    ("window.rows", "Rows", Kind::Int(Some((1.0, 1000.0)))),
    ("window.confirm_close", "Confirm before closing", Kind::Bool),
    (
        "window.quit_after_last_window",
        "Quit after last window",
        Kind::Bool,
    ),
    (
        "window.app_icon_visibility",
        "App icon visibility",
        Kind::Enum(APP_ICON_VISIBILITY),
    ),
    (
        "window.unfocused_split_dim",
        "Dim unfocused splits",
        Kind::Float(Some((0.0, 1.0))),
    ),
    (
        "window.active_pane_border",
        "Active pane border",
        Kind::Bool,
    ),
    ("window.auto_balance", "Balance splits", Kind::Bool),
    ("window.pane_headers", "Pane headers", Kind::Enum(PANE_HEADERS)),
    (
        "window.toolbar_visibility",
        "Toolbar visibility",
        Kind::Enum(TOOLBAR_VISIBILITY),
    ),
    (
        "window.pane_gap",
        "Gap between splits",
        Kind::Float(Some((0.0, 64.0))),
    ),
    (
        "window.focus_follows_mouse",
        "Focus follows mouse",
        Kind::Bool,
    ),
    ("window.pinch_to_zoom", "Pinch to zoom font size", Kind::Bool),
    (
        "window.animation_speed",
        "Animation speed",
        Kind::Enum(ANIMATION_SPEED),
    ),
    ("window.tab_style", "Tabs", Kind::Enum(TAB_STYLE)),
    (
        "window.sidebar_width",
        "Sidebar width",
        Kind::Float(Some((180.0, 480.0))),
    ),
    (
        "window.sidebar_group_by_repo",
        "Group tabs by repository",
        Kind::Bool,
    ),
    (
        "window.sidebar_all_workspaces",
        "Tabs from all workspaces",
        Kind::Bool,
    ),
    ("window.sidebar_by_host", "Tabs by host", Kind::Bool),
    ("window.sidebar_host", "Sidebar host", Kind::Text),
    ("window.sidebar_active_only", "Only active tabs", Kind::Bool),
    ("window.sidebar_compact", "Compact tabs", Kind::Bool),
    (
        "window.sidebar_usage_claude",
        "Claude Code usage limits in sidebar",
        Kind::Bool,
    ),
    (
        "window.sidebar_usage_codex",
        "Codex usage limits in sidebar",
        Kind::Bool,
    ),
    (
        "window.sidebar_usage_agy",
        "Antigravity usage limits in sidebar",
        Kind::Bool,
    ),
    (
        "window.mouse_navigation_buttons",
        "Mouse back/forward buttons switch tabs",
        Kind::Bool,
    ),
    ("cursor.style", "Style", Kind::Enum(CURSOR_STYLE)),
    ("cursor.blink", "Blink", Kind::Bool),
    (
        "cursor.thickness",
        "Beam and underline thickness",
        Kind::Float(Some((0.0, 20.0))),
    ),
    ("cursor.shader", "Cursor shader", Kind::Enum(CURSOR_SHADER)),
    (
        "cursor.shader_custom_path",
        "Custom cursor shader path",
        Kind::Text,
    ),
    (
        "cursor.shader_min_distance",
        "Minimum horizontal jump (cells)",
        Kind::Int(Some((
            0.0,
            crate::schema::MAX_CURSOR_SHADER_MIN_DISTANCE as f64,
        ))),
    ),
    ("colors.theme", "Theme", Kind::Theme),
    ("colors.foreground", "Text color", Kind::Color),
    ("colors.background", "Background color", Kind::Color),
    ("colors.cursor", "Cursor color", Kind::Color),
    ("colors.cursor_text", "Cursor text color", Kind::Color),
    (
        "colors.selection_foreground",
        "Selected text color",
        Kind::Color,
    ),
    (
        "colors.selection_background",
        "Selection color",
        Kind::Color,
    ),
    ("colors.palette", "ANSI palette", Kind::List),
    (
        "colors.bold_is_bright",
        "Bold text uses bright colors",
        Kind::Bool,
    ),
    (
        "colors.improve_contrast",
        "Improve text contrast",
        Kind::Bool,
    ),
    (
        "colors.theme_palette",
        "Force theme palette for text",
        Kind::Bool,
    ),
    (
        "colors.blend_backgrounds",
        "Blend program backgrounds",
        Kind::Bool,
    ),
    (
        "colors.display_p3",
        "Use Display P3 color space",
        Kind::Bool,
    ),
    (
        "colors.linear_blending",
        "Linear glyph blending",
        Kind::Bool,
    ),
    (
        "colors.theme_icons",
        "Theme terminal and process icons",
        Kind::Bool,
    ),
    (
        "terminal.scrollback",
        "Scrollback lines",
        Kind::Int(Some((0.0, 10_000_000.0))),
    ),
    ("terminal.shell", "Shell command", Kind::Table),
    ("terminal.env", "Environment variables", Kind::Table),
    ("terminal.term", "TERM", Kind::Text),
    (
        "terminal.shell_integration",
        "Shell integration",
        Kind::Bool,
    ),
    ("terminal.osc52", "OSC 52 clipboard", Kind::Enum(OSC52)),
    (
        "terminal.kitty_keyboard",
        "Kitty keyboard protocol",
        Kind::Bool,
    ),
    (
        "terminal.kitty_graphics",
        "Kitty graphics protocol",
        Kind::Bool,
    ),
    (
        "terminal.image_memory_mib",
        "Image memory (MiB)",
        Kind::Int(Some((0.0, 16384.0))),
    ),
    ("terminal.word_separators", "Word separators", Kind::Text),
    ("terminal.copy_on_select", "Copy on select", Kind::Bool),
    (
        "terminal.selection_corner_radius",
        "Selection corner radius",
        Kind::Float(Some((0.0, 32.0))),
    ),
    ("terminal.copy_pulse", "Pulse selection on copy", Kind::Bool),
    (
        "terminal.scroll_multiplier",
        "Lines per wheel step",
        Kind::Float(Some((0.01, 100.0))),
    ),
    ("terminal.smooth_scroll", "Smooth scrolling", Kind::Bool),
    ("terminal.smooth_resize", "Smooth resize", Kind::Bool),
    ("terminal.tab_completion", "Tab completion", Kind::Bool),
    (
        "terminal.custom_url_schemes",
        "Custom URL schemes",
        Kind::Enum(CUSTOM_URL_SCHEMES),
    ),
    (
        "terminal.trusted_url_schemes",
        "Trusted URL schemes",
        Kind::List,
    ),
    (
        "terminal.terminal_anchor",
        "Terminal anchor",
        Kind::Enum(TERMINAL_ANCHOR),
    ),
    (
        "terminal.command_blocks_gutter",
        "Command block gutter",
        Kind::Enum(COMMAND_BLOCKS_GUTTER),
    ),
    (
        "terminal.command_blocks_sticky_header",
        "Sticky command header",
        Kind::Enum(COMMAND_BLOCKS_STICKY_HEADER),
    ),
    (
        "terminal.command_blocks_badges",
        "Command block badges",
        Kind::Bool,
    ),
    (
        "terminal.command_lenses",
        "Command lenses",
        Kind::Bool,
    ),
    (
        "terminal.disabled_lenses",
        "Disabled command lenses",
        Kind::List,
    ),
    ("session.persist", "Restore layout and agents", Kind::Bool),
    (
        "session.persist_scrollback_encrypted",
        "Persist encrypted scrollback across reboots",
        Kind::Bool,
    ),
    (
        "session.persist_scrollback_ttl_secs",
        "Encrypted scrollback TTL (seconds, 0 = disabled)",
        Kind::Int(Some((
            0.0,
            crate::schema::MAX_PERSIST_SCROLLBACK_TTL_SECS as f64,
        ))),
    ),
    (
        "session.snapshot_interval_secs",
        "Snapshot interval (seconds)",
        Kind::Int(None),
    ),
    ("session.quit", "Quitting the app", Kind::Enum(QUIT)),
    (
        "session.resume_agents",
        "Resume agents after restart",
        Kind::Bool,
    ),
    (
        "session.resume_programs",
        "Resume programs (OSC 7577)",
        Kind::Enum(RESUME_PROGRAMS),
    ),
    (
        "session.resume_default_rules",
        "Built-in program resume rules",
        Kind::Bool,
    ),
    (
        "session.resume_detect_foreground",
        "Detect foreground programs for resume",
        Kind::Bool,
    ),
    (
        "session.resume_rules",
        "Program resume trust rules",
        Kind::Table,
    ),
    (
        "session.daemon_idle_exit_secs",
        "Daemon exits after idle (seconds, 0 = never)",
        Kind::Int(None),
    ),
    (
        "session.idle_suspend_secs",
        "Suspend idle scrollback (seconds, 0 = never)",
        Kind::Int(Some((0.0, 86400.0))),
    ),
    (
        "security.auto_secure_input",
        "Secure keyboard entry at password prompts",
        Kind::Bool,
    ),
    (
        "security.secure_input_indicator",
        "Lock badge while secure input is on",
        Kind::Bool,
    ),
    (
        "security.confirm_multiline_paste",
        "Confirm multi-line paste",
        Kind::Bool,
    ),
    ("notifications.enabled", "Notifications", Kind::Bool),
    (
        "notifications.command_finished_secs",
        "Long command finished after (seconds)",
        Kind::Int(None),
    ),
    (
        "notifications.program_notifications",
        "Notifications from programs",
        Kind::Bool,
    ),
    ("notifications.bell_badge", "Bell badge", Kind::Bool),
    ("agents.detect", "Detect agents", Kind::Bool),
    (
        "agents.idle_after_ms",
        "Idle after (milliseconds)",
        Kind::Int(None),
    ),
    (
        "agents.session_titles",
        "Name tabs after agent sessions",
        Kind::Bool,
    ),
    (
        "agents.default_view",
        "Default agent pane view",
        Kind::Enum(AGENT_DEFAULT_VIEW),
    ),
    (
        "agents.bring_to_middle",
        "Bring waiting agents to middle",
        Kind::Bool,
    ),
    (
        "agents.bring_to_middle_pause_ms",
        "Typing pause before waiting overlay (milliseconds)",
        Kind::Int(Some((
            crate::schema::MIN_BRING_TO_MIDDLE_PAUSE_MS as f64,
            crate::schema::MAX_BRING_TO_MIDDLE_PAUSE_MS as f64,
        ))),
    ),
    (
        "agents.parked_urgency_sort",
        "Sort parked panes by urgency",
        Kind::Bool,
    ),
    ("agents.define", "Custom agents", Kind::Table),
    ("agents.presets", "Launch presets", Kind::Table),
    ("agents.install_hooks", "Install status hooks", Kind::Bool),
    (
        "agents.policy.default",
        "Permission policy default",
        Kind::Enum(POLICY_DEFAULT),
    ),
    (
        "agents.policy.audit_enabled",
        "Record permission audit log",
        Kind::Bool,
    ),
    (
        "agents.policy.audit_max_entries",
        "Audit log retention limit",
        Kind::Int(Some((10.0, 10_000.0))),
    ),
    ("agents.policy.rules", "Permission policy rules", Kind::Table),
    ("plugins.enabled", "Run plugins", Kind::Bool),
    ("plugins.disabled", "Disabled plugins", Kind::List),
    ("plugins.settings", "Plugin settings", Kind::Table),
    ("ai.enabled", "AI features", Kind::Bool),
    ("ai.provider", "Provider", Kind::Enum(crate::AI_PROVIDERS)),
    ("ai.endpoint", "Endpoint URL", Kind::Text),
    ("ai.model", "Model", Kind::Text),
    ("ai.api_key", "API key", Kind::Text),
    ("ai.api_key_env", "API key env var", Kind::Text),
    (
        "ai.timeout_secs",
        "Request timeout (seconds)",
        Kind::Int(Some((1.0, 120.0))),
    ),
    ("ai.allow_remote_send", "Allow remote endpoint", Kind::Bool),
    ("ai.titles", "Name tabs after the task", Kind::Bool),
    ("ai.status", "Detect waiting agents", Kind::Bool),
    (
        "ai.notifications",
        "Summarize agent notifications",
        Kind::Bool,
    ),
    ("ai.explain", "Explain last command", Kind::Bool),
    ("programs.detect", "Detect programs", Kind::Bool),
    ("programs.names", "Show program names", Kind::Bool),
    (
        "programs.nvim_split_delegation",
        "Delegate splits to Neovim (thurm-nvim)",
        Kind::Bool,
    ),
    ("programs.define", "Custom programs", Kind::Table),
    ("push.enabled", "Allow phone push notifications", Kind::Bool),
    ("push.relay", "Push relay", Kind::Text),
    ("push.code", "Push relay code", Kind::Text),
    ("ios.manifest_url", "Install manifest address", Kind::Text),
    ("ios.port", "Install page port", Kind::Int(Some((0.0, 65535.0)))),
    ("ssh_agent", "SSH agent", Kind::Enum(SSH_AGENT)),
    ("ssh_agent_socket", "Custom socket path", Kind::Text),
    ("tailscale.enabled", "Serve over Tailscale", Kind::Bool),
    ("tailscale.web", "Browser client", Kind::Bool),
    ("tailscale.hostname", "Tailnet hostname", Kind::Text),
    (
        "tailscale.allow_tailnet_members",
        "Allow tailnet members",
        Kind::Bool,
    ),
    ("tailscale.advertise_tags", "Tailnet tags", Kind::List),
    ("tailscale.auth_key_file", "Auth key file", Kind::Text),
    (
        "tailscale.host_listen",
        "Listen through this Mac's Tailscale",
        Kind::Text,
    ),
    (
        "tailscale.host_allow_identified",
        "Admit every identified caller",
        Kind::Bool,
    ),
    ("tailscale.control_url", "Coordination server", Kind::Text),
    ("tailscale.plain_listen", "Plain listener", Kind::Text),
    (
        "tailscale.serve_socket",
        "Socket for tailscale serve",
        Kind::Bool,
    ),
    (
        "tailscale.web_iroh_connect_origins",
        "Web Iroh CSP connect origins",
        Kind::List,
    ),
    ("iroh.listen.enabled", "Serve over Iroh", Kind::Bool),
    ("iroh.listen.discovery", "Endpoint discovery", Kind::Bool),
    ("iroh.listen.relay_url", "Custom relay URL", Kind::Text),
    ("updates.channel", "Channel", Kind::Enum(UPDATE_CHANNEL)),
    (
        "updates.check_automatically",
        "Check automatically",
        Kind::Bool,
    ),
    (
        "updates.download_automatically",
        "Download automatically",
        Kind::Bool,
    ),
    (
        "updates.quiet_update_relaunch",
        "Quietly relaunch when idle",
        Kind::Bool,
    ),
    ("quick_terminal.hotkey", "Shortcut", Kind::Text),
    (
        "quick_terminal.position",
        "Edge",
        Kind::Enum(QUICK_POSITION),
    ),
    ("quick_terminal.size", "Size", Kind::Float(Some((0.0, 1.0)))),
    (
        "quick_terminal.autohide",
        "Hide when focus moves away",
        Kind::Bool,
    ),
    ("quick_terminal.screen", "Screen", Kind::Enum(QUICK_SCREEN)),
    (
        "quick_terminal.animation_duration",
        "Slide animation (seconds)",
        Kind::Float(Some((0.0, 5.0))),
    ),
    (
        "quick_terminal.opacity",
        "Opacity",
        Kind::Float(Some((0.0, 1.0))),
    ),
    ("keybindings", "Key bindings", Kind::Table),
    ("commands", "Commands", Kind::Table),
    ("on", "Event hooks", Kind::Table),
    ("wireguard", "WireGuard tunnels", Kind::Table),
    ("remote", "Remote hosts", Kind::Table),
];

/// Every option the window shows.
pub fn schema() -> Vec<Setting> {
    cached_schema().to_vec()
}

fn cached_schema() -> &'static [Setting] {
    static SCHEMA: OnceLock<Vec<Setting>> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        let mut out = Vec::new();
        for (key, label, kind) in OPTIONS {
            out.push(Setting {
                key: (*key).to_owned(),
                label: (*label).to_owned(),
                kind: *kind,
            });
            if *key == "notifications.bell_badge" {
                for (state, state_label) in NOTICE_STATES {
                    for (field, field_label, kind) in NOTICE_FIELDS {
                        out.push(Setting {
                            key: format!("notifications.{state}.{field}"),
                            label: format!("{state_label}: {field_label}"),
                            kind: *kind,
                        });
                    }
                }
            }
        }
        out
    })
}

fn cached_default_docs() -> &'static BTreeMap<String, String> {
    static DOCS: OnceLock<BTreeMap<String, String>> = OnceLock::new();
    DOCS.get_or_init(|| scan(DEFAULT_CONFIG_TOML).docs)
}

fn cached_default_config_json() -> &'static Json {
    static DEFAULTS: OnceLock<Json> = OnceLock::new();
    DEFAULTS.get_or_init(|| serde_json::to_value(Config::default()).unwrap_or(Json::Null))
}

fn matches_overlay_key(applied_key: &str, setting_key: &str) -> bool {
    applied_key == setting_key
        || (applied_key.starts_with(setting_key)
            && applied_key.as_bytes().get(setting_key.len()) == Some(&b'.'))
        || (setting_key.starts_with(applied_key)
            && setting_key.as_bytes().get(applied_key.len()) == Some(&b'.'))
}

fn warning_for_setting<'a>(warnings: &'a [String], key: &str) -> Option<&'a String> {
    warnings.iter().find(|w| {
        w.strip_prefix("settings.toml: ")
            .and_then(|rest| rest.strip_prefix(key))
            .is_some_and(|rest| rest.starts_with(' '))
    })
}

/// The window's view of the config at `config`: every setting with its value, default, where
/// the value comes from (`"default"`, `"file"` or `"overlay"`) and its comment, plus the
/// files, the warnings about the overlay and an error when `config.toml` does not load.
pub fn view_at(config: &Path) -> Json {
    let overlay_path = overlay::path_beside(config);
    let base_text = std::fs::read_to_string(config).unwrap_or_default();
    let overlay_text = overlay::read(&overlay_path).unwrap_or_default();
    let defaults = cached_default_config_json();
    let (cfg_loaded, cfg, warnings, error) = match Config::load_with_warnings_from(config) {
        Ok((cfg, warnings)) => (
            Some(cfg.clone()),
            serde_json::to_value(&cfg).unwrap_or(Json::Null),
            warnings,
            None,
        ),
        Err(e) => (None, defaults.clone(), vec![], Some(e.message)),
    };
    let mut base: Table = toml::from_str(&base_text).unwrap_or_default();
    redact_toml_secrets(&mut base);
    let mut overlay_table: Table = toml::from_str(&overlay_text).unwrap_or_default();
    redact_toml_secrets(&mut overlay_table);
    let applied = overlay::merge(&base_text, &overlay_text)
        .map(|merged| merged.applied)
        .unwrap_or_default();
    let docs = cached_default_docs();
    let settings: Vec<Json> = cached_schema()
        .iter()
        .map(|s| {
            let path: Vec<&str> = s.key.split('.').collect();
            let warning = warning_for_setting(&warnings, &s.key).cloned();
            // A whole notification row in the overlay also sets each of its cells.
            let from_overlay = applied.iter().any(|a| matches_overlay_key(a, &s.key));
            let source = if from_overlay {
                "overlay"
            } else if lookup_toml(&base, &path).is_some() {
                "file"
            } else {
                "default"
            };
            let default = if s.key == "colors.theme" {
                json!(DEFAULT_THEME)
            } else {
                lookup_json(defaults, &path).cloned().unwrap_or(Json::Null)
            };
            let mut item = json!({
                "key": s.key,
                "section": section_of(&s.key),
                "label": s.label,
                "kind": s.kind.name(),
                "value": lookup_json(&cfg, &path).cloned().unwrap_or(Json::Null),
                "default": default,
                "source": source,
                "file_value": lookup_toml(&base, &path)
                    .and_then(|v| serde_json::to_value(v).ok())
                    .unwrap_or(Json::Null),
                "doc": doc_for(docs, &s.key),
                "warning": warning,
            });
            if let Kind::Enum(options) = s.kind {
                item["options"] = json!(options);
            }
            let range = match s.kind {
                Kind::Int(range) | Kind::Float(range) => range,
                _ => None,
            };
            if let Some((min, max)) = range {
                item["min"] = json!(min);
                item["max"] = json!(max);
            }
            if let ["notifications", state, field] = path.as_slice()
                && NOTICE_STATES.iter().any(|(name, _)| name == state)
            {
                item["row"] = json!(state);
                item["column"] = json!(field);
                if item["doc"].as_str() == Some("") {
                    item["doc"] = json!(doc_for(docs, "notifications.working"));
                }
            }
            if s.key == "keybindings" {
                item["overlay_value"] = lookup_toml(&overlay_table, &path)
                    .and_then(|v| serde_json::to_value(v).ok())
                    .unwrap_or(Json::Null);
            }
            if s.key == "wireguard" {
                item["overlay_value"] = lookup_toml(&overlay_table, &path)
                    .and_then(|v| serde_json::to_value(v).ok())
                    .unwrap_or(Json::Null);
                item["profiles"] = json!(wireguard_profile_summaries(
                    cfg_loaded.as_ref(),
                    &base,
                    &overlay_table,
                    &applied,
                ));
            }
            item
        })
        .collect();
    json!({
        "config_path": config.display().to_string(),
        "overlay_path": overlay_path.display().to_string(),
        "config_read_only": crate::config_read_only(config),
        "overlay_exists": overlay_path.exists(),
        "sections": SECTIONS.iter().map(|(id, label)| json!({ "id": id, "label": label })).collect::<Vec<_>>(),
        "settings": settings,
        "warnings": warnings,
        "error": error,
    })
}

fn wireguard_profile_summaries(
    cfg: Option<&Config>,
    base: &Table,
    overlay_table: &Table,
    applied: &[String],
) -> Vec<Json> {
    let Some(cfg) = cfg else {
        return Vec::new();
    };
    let base_wg = base.get("wireguard").and_then(Value::as_table);
    let overlay_wg = overlay_table.get("wireguard").and_then(Value::as_table);
    cfg.wireguard
        .iter()
        .map(|(name, wg)| {
            let profile_key = format!("wireguard.{name}");
            let in_file = base_wg.is_some_and(|t| t.contains_key(name));
            let in_overlay = overlay_wg.is_some_and(|t| t.contains_key(name))
                && applied.iter().any(|a| matches_overlay_key(a, &profile_key));
            let source = if in_overlay { "overlay" } else { "file" };
            json!({
                "name": name,
                "source": source,
                "in_file": in_file,
                "in_overlay": in_overlay,
                "endpoint": wg.endpoint,
                "server_public_key": wg.server_public_key,
                "address": wg.address,
                "config_file": wg.config_file,
                "private_key_file": wg.private_key_file,
                "preshared_key_file": wg.preshared_key_file,
                "mtu": wg.mtu,
                "persistent_keepalive": wg.persistent_keepalive_secs,
                "allowed_ips": wg.allowed_ips,
                "has_private_key": wg.private_key.is_some() || wg.private_key_file.is_some(),
                "has_preshared_key": wg.preshared_key.is_some() || wg.preshared_key_file.is_some(),
            })
        })
        .collect()
}

fn redact_toml_secrets(root: &mut Table) {
    if let Some(wg) = root.get_mut("wireguard") {
        redact_toml_value_secrets(wg);
    }
    if let Some(toml::Value::Table(ai)) = root.get_mut("ai")
        && let Some(val) = ai.get_mut("api_key")
    {
        *val = toml::Value::String(crate::REDACTED_SENTINEL.to_owned());
    }
}

fn redact_toml_value_secrets(value: &mut toml::Value) {
    match value {
        toml::Value::Table(table) => {
            for (k, v) in table.iter_mut() {
                if matches!(k.as_str(), "private_key" | "preshared_key") {
                    *v = toml::Value::String(crate::REDACTED_SENTINEL.to_owned());
                } else {
                    redact_toml_value_secrets(v);
                }
            }
        }
        toml::Value::Array(items) => {
            for item in items.iter_mut() {
                redact_toml_value_secrets(item);
            }
        }
        _ => {}
    }
}

/// [`view_at`] for the config file of this user.
pub fn view() -> Json {
    view_at(&config_path())
}

/// Sets the option `key` to `value` in the settings overlay of the config at `config`, checked
/// as the config would load it. `null` removes the overlay's value, so the file's or the
/// default's shows again. The config file itself is never written.
pub fn set_at(config: &Path, key: &str, value: &Json) -> Result<(), String> {
    let parts: Vec<&str> = key.split('.').collect();
    match parts.as_slice() {
        ["notifications", state] | ["notifications", state, _] if is_notice_state(state) => {
            return set_notice(config, key, state, value);
        }
        _ => {}
    }
    let setting = cached_schema()
        .iter()
        .find(|s| s.key == key)
        .ok_or_else(|| format!("{key:?} is not a setting"))?;
    let literal = match value {
        Json::Null => None,
        _ if key == "ai.api_key" => {
            let raw = value
                .as_str()
                .ok_or_else(|| format!("{key}: expected text"))?;
            if raw.trim().is_empty() {
                None
            } else if raw.trim() == crate::REDACTED_SENTINEL {
                return Err(format!(
                    "{key}: cannot set value to {}",
                    crate::REDACTED_SENTINEL
                ));
            } else if raw
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
            {
                return Err(format!("{key}: must not contain control characters"));
            } else {
                Some(toml_edit::Value::from(raw).to_string())
            }
        }
        _ if key == "terminal.disabled_lenses" => {
            let raw_items = parse_string_list(value).map_err(|e| format!("{key}: {e}"))?;
            if raw_items.len() > 128 {
                return Err(format!("{key}: at most 128 entries"));
            }
            let mut normalized = Vec::with_capacity(raw_items.len());
            for item in raw_items {
                let id = item.trim();
                if id.is_empty()
                    || id.len() > 64
                    || !id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
                {
                    return Err(format!(
                        "{key}: invalid lens id {item:?} (expected [a-zA-Z0-9._-]+, max 64 bytes)"
                    ));
                }
                if !normalized.iter().any(|existing: &String| existing == id) {
                    normalized.push(id.to_owned());
                }
            }
            Some(
                toml_edit::Value::Array(normalized.iter().map(String::as_str).collect())
                    .to_string(),
            )
        }
        _ if key == "terminal.trusted_url_schemes" => {
            let raw_items = parse_string_list(value).map_err(|e| format!("{key}: {e}"))?;
            let normalized = crate::normalize_trusted_url_schemes(&raw_items)?;
            Some(
                toml_edit::Value::Array(normalized.iter().map(String::as_str).collect())
                    .to_string(),
            )
        }
        _ if key == "iroh.listen.relay_url" => {
            let raw = value
                .as_str()
                .ok_or_else(|| format!("{key}: expected text"))?;
            if raw.trim().is_empty() {
                None
            } else {
                let normalized = crate::validate_iroh_relay_url(raw)
                    .map_err(|e| format!("{key}: {e}"))?;
                Some(toml_edit::Value::from(normalized.as_str()).to_string())
            }
        }
        _ if key == "ios.manifest_url" => {
            let raw = value
                .as_str()
                .ok_or_else(|| format!("{key}: expected text"))?;
            // Empty turns installs off, also when config.toml has an address.
            let url = if raw.trim().is_empty() {
                String::new()
            } else {
                crate::validate_ios_manifest_url(raw).map_err(|e| format!("{key}: {e}"))?
            };
            Some(toml_edit::Value::from(url).to_string())
        }
        _ if key == "window.pane_headers" && value.is_boolean() => {
            let mapped = if value.as_bool() == Some(true) {
                "always"
            } else {
                "hidden"
            };
            Some(toml_edit::Value::from(mapped).to_string())
        }
        _ => Some(literal(setting.kind, value).map_err(|e| format!("{key}: {e}"))?),
    };
    overlay::write(config, key, literal.as_deref())
}

fn is_notice_state(name: &str) -> bool {
    NOTICE_STATES.iter().any(|(state, _)| *state == name)
}

/// A cell of the notification matrix, or a whole row (`notifications.STATE`). A row is kept
/// whole in the overlay, since serde fills a missing cell with the wrong default: a cell's value
/// goes in with the row's other cells as they are now, and a reset (null) takes the whole row
/// back to the file's.
fn set_notice(config: &Path, key: &str, state: &str, value: &Json) -> Result<(), String> {
    let row = format!("notifications.{state}");
    // The overlay holds whole rows, so a row is only ever reset; its cells are set one by one.
    if key == row && !value.is_null() {
        return Err(format!("{key}: set its cells, or null to reset the row"));
    }
    if value.is_null() {
        return overlay::write(config, &row, None);
    }
    let prefix = format!("{row}.");
    let field = key.strip_prefix(prefix.as_str()).unwrap_or_default();
    if NOTICE_FIELDS.iter().all(|(name, _, _)| *name != field) {
        return Err(format!("{key:?} is not a setting"));
    }
    let (cfg, _) = Config::load_with_warnings_from(config).map_err(|e| e.to_string())?;
    let current = serde_json::to_value(&cfg).unwrap_or(Json::Null);
    let mut cells = Vec::new();
    for (name, _, kind) in NOTICE_FIELDS {
        let new = if *name == field {
            value.clone()
        } else {
            lookup_json(&current, &["notifications", state, *name])
                .cloned()
                .unwrap_or(Json::Null)
        };
        let cell = literal(*kind, &new).map_err(|e| format!("{key}: {e}"))?;
        cells.push(format!("{name} = {cell}"));
    }
    overlay::write(config, &row, Some(&format!("{{ {} }}", cells.join(", "))))
}

/// [`set_at`] for the config file of this user.
pub fn set(key: &str, value: &Json) -> Result<(), String> {
    set_at(&config_path(), key, value)
}

/// Returns the effective value of setting `key` in `cfg` as JSON, redacting table secrets.
pub fn value_of(cfg: &Config, key: &str) -> Result<Json, String> {
    if !cached_schema().iter().any(|s| s.key == key) {
        return Err(format!("{key:?} is not a setting"));
    }
    let mut root = serde_json::to_value(cfg).map_err(|e| e.to_string())?;
    if key == "wireguard"
        && let Some(wg) = root.get_mut("wireguard")
    {
        redact_json_secrets(wg);
    }
    if (key == "ai" || key == "ai.api_key")
        && let Some(ai) = root.get_mut("ai")
    {
        redact_json_secrets(ai);
    }
    let path: Vec<&str> = key.split('.').collect();
    let val = lookup_json(&root, &path).cloned().unwrap_or(Json::Null);
    if key == "colors.theme" && val.is_null() {
        return Ok(json!(DEFAULT_THEME));
    }
    Ok(val)
}

fn redact_json_secrets(value: &mut Json) {
    match value {
        Json::Object(map) => {
            for (k, v) in map.iter_mut() {
                if matches!(k.as_str(), "private_key" | "preshared_key" | "api_key")
                    && !v.is_null()
                {
                    *v = Json::String(crate::REDACTED_SENTINEL.to_owned());
                } else {
                    redact_json_secrets(v);
                }
            }
        }
        Json::Array(items) => {
            for item in items.iter_mut() {
                redact_json_secrets(item);
            }
        }
        _ => {}
    }
}

/// Sets or clears one `[keybindings]` entry (`chord` -> `action`) in `settings.toml` beside
/// `config`, without splitting `chord` on `.`. `None` removes the override from `settings.toml`.
pub fn set_keybinding_at(config: &Path, chord: &str, action: Option<&str>) -> Result<(), String> {
    let normalized = crate::normalize_key_sequence(chord)?;
    let _lock = overlay::lock_beside(config)?;
    let file = overlay::path_beside(config);
    let text = overlay::read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e: toml_edit::TomlError| {
        crate::edit::format_toml_error(&text, e.message(), e.span())
    })?;

    match action {
        Some(act) => {
            let trimmed = act.trim();
            if trimmed.is_empty() {
                return Err("keybinding action cannot be empty".into());
            }
            if trimmed.chars().count() > 128 {
                return Err("keybinding action exceeds 128 characters".into());
            }
            if trimmed
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
            {
                return Err("keybinding action must not contain control characters".into());
            }
            let table = doc
                .entry("keybindings")
                .or_insert_with(toml_edit::table)
                .as_table_like_mut()
                .ok_or_else(|| "[keybindings] is not a table".to_owned())?;
            for k in matching_keybinding_keys(table, chord, &normalized) {
                table.remove(&k);
            }
            table.insert(&normalized, toml_edit::value(trimmed));
        }
        None => {
            if let Some(table) = doc
                .get_mut("keybindings")
                .and_then(toml_edit::Item::as_table_like_mut)
            {
                for k in matching_keybinding_keys(table, chord, &normalized) {
                    table.remove(&k);
                }
                if table.is_empty() {
                    doc.remove("keybindings");
                }
            }
        }
    }

    let out = doc.to_string();
    let base = overlay::read(config).map_err(|e| format!("{}: {e}", config.display()))?;
    let warnings = overlay::merge(&base, &out)?.warnings;
    if let Some(w) = warnings
        .iter()
        .find(|w| w.starts_with("settings.toml: keybindings"))
    {
        return Err(w.clone());
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    overlay::write_file(&file, &out, false).map_err(|e| format!("{}: {e}", file.display()))
}

/// [`set_keybinding_at`] for the config file of this user.
pub fn set_keybinding(chord: &str, action: Option<&str>) -> Result<(), String> {
    set_keybinding_at(&config_path(), chord, action)
}

fn matching_keybinding_keys(
    table: &dyn toml_edit::TableLike,
    chord: &str,
    normalized: &str,
) -> Vec<String> {
    table
        .iter()
        .filter(|&(k, _)| {
            k == chord
                || crate::normalize_key_sequence(k)
                    .ok()
                    .is_some_and(|n| n == normalized)
        })
        .map(|(k, _)| k.to_owned())
        .collect()
}

/// The settings overlay of this user, created (with a short header) if it does not exist.
pub fn open_overlay() -> std::io::Result<PathBuf> {
    overlay::ensure(&config_path())
}

/// `value` as the TOML literal the option of `kind` takes. Numbers keep two decimals.
fn literal(kind: Kind, value: &Json) -> Result<String, String> {
    let text = || value.as_str().ok_or_else(|| "expected text".to_owned());
    match kind {
        Kind::Bool => value
            .as_bool()
            .map(|b| b.to_string())
            .ok_or_else(|| "expected true or false".to_owned()),
        Kind::Int(range) => {
            let n = value.as_i64().ok_or("expected a whole number")?;
            within(n as f64, range)?;
            Ok(n.to_string())
        }
        Kind::Float(range) => {
            let x = value
                .as_f64()
                .filter(|x| x.is_finite())
                .ok_or("expected a number")?;
            within(x, range)?;
            let x = (x * 100.0).round() / 100.0;
            within(x, range)?;
            Ok(format!("{x:?}"))
        }
        Kind::Text | Kind::Font | Kind::FontStyle => {
            let s = text()?;
            if s.contains('\0') {
                return Err("must not contain NUL bytes".to_owned());
            }
            Ok(toml_edit::Value::from(s).to_string())
        }
        Kind::Color => {
            let color = text()?;
            parse_color(color).ok_or("expected a color such as #1b2029")?;
            Ok(toml_edit::Value::from(color).to_string())
        }
        Kind::Theme => {
            let spec = ThemeSpec::parse(text()?);
            spec.validate()?;
            Ok(toml_edit::Value::from(spec.to_string()).to_string())
        }
        Kind::List => {
            let items = parse_string_list(value)?;
            Ok(toml_edit::Value::Array(items.iter().map(String::as_str).collect()).to_string())
        }
        Kind::Enum(options) => {
            let word = text()?;
            if options.contains(&word) {
                Ok(toml_edit::Value::from(word).to_string())
            } else {
                Err(format!("expected one of {}", options.join(", ")))
            }
        }
        Kind::Table => Err("edit this one in the file".to_owned()),
    }
}

fn parse_string_list(value: &Json) -> Result<Vec<String>, String> {
    match value {
        Json::Array(items) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "expected a list of text".to_owned())
            })
            .collect(),
        _ => value
            .as_str()
            .ok_or_else(|| "expected text".to_owned())
            .map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                    .map(str::to_owned)
                    .collect()
            }),
    }
}

fn within(x: f64, range: Option<(f64, f64)>) -> Result<(), String> {
    match range {
        Some((lo, hi)) if !(lo..=hi).contains(&x) => Err(format!("must be from {lo} to {hi}")),
        _ => Ok(()),
    }
}

fn section_of(key: &str) -> &'static str {
    match key.split('.').next() {
        Some("colors" | "cursor") => "appearance",
        Some("keybindings" | "commands" | "on") => "keys",
        Some(
            "remote" | "push" | "ios" | "tailscale" | "wireguard" | "iroh" | "ssh_agent"
            | "ssh_agent_socket",
        ) => "remotes",
        Some(top) => SECTIONS
            .iter()
            .find(|(id, _)| *id == top)
            .map_or("", |&(id, _)| id),
        None => "",
    }
}

fn lookup_toml<'a>(table: &'a Table, path: &[&str]) -> Option<&'a Value> {
    match path {
        [] => None,
        [last] => table.get(*last),
        [first, rest @ ..] => match table.get(*first)? {
            Value::Table(child) => lookup_toml(child, rest),
            _ => None,
        },
    }
}

fn lookup_json<'a>(value: &'a Json, path: &[&str]) -> Option<&'a Json> {
    path.iter().try_fold(value, |v, key| v.get(*key))
}

/// The comments of the default config, by the dotted path of the option or table they sit
/// above, and the paths the file sets (active or commented out).
#[derive(Default)]
struct Scan {
    docs: BTreeMap<String, String>,
    /// Tables and their headers, active or commented out.
    present: BTreeSet<String>,
    /// Options (`key = value` lines, active or commented out), by dotted path.
    options: BTreeSet<String>,
}

fn scan(text: &str) -> Scan {
    let lines: Vec<&str> = text.lines().collect();
    let mut scan = Scan::default();
    let mut section = String::new();
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        let body = trimmed.strip_prefix('#').map_or(trimmed, str::trim_start);
        if let Some(rest) = body.strip_prefix('[') {
            let name = rest
                .trim_start_matches('[')
                .split(']')
                .next()
                .unwrap_or_default()
                .trim();
            let valid = name.split('.').all(|part| {
                !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            });
            if valid && !name.is_empty() {
                section = name.to_owned();
                scan.present.insert(section.clone());
                scan.docs
                    .entry(section.clone())
                    .or_insert_with(|| doc_above(&lines, i));
            }
            continue;
        }
        if let Some(name) = assigned(body) {
            let path = if section.is_empty() {
                name.to_owned()
            } else {
                format!("{section}.{name}")
            };
            scan.options.insert(path.clone());
            scan.docs
                .entry(path.clone())
                .or_insert_with(|| doc_above(&lines, i));
            scan.present.insert(path);
        }
    }
    scan
}

/// The key of a `key = value` line.
fn assigned(body: &str) -> Option<&str> {
    let end = body.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))?;
    let (name, rest) = body.split_at(end);
    (!name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && rest.trim_start().starts_with('='))
    .then_some(name)
}

/// The comment block directly above line `index`, as one paragraph.
fn doc_above(lines: &[&str], index: usize) -> String {
    let mut block = Vec::new();
    for line in lines[..index].iter().rev() {
        let Some(rest) = line.trim().strip_prefix('#') else {
            break;
        };
        let rest = rest.trim_start();
        if rest.starts_with('[') || assigned(rest).is_some() {
            break;
        }
        block.push(rest);
    }
    block
        .iter()
        .rev()
        .flat_map(|l| l.split_whitespace())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The comment of `key`, or of the nearest table above it that has one.
fn doc_for(docs: &BTreeMap<String, String>, key: &str) -> String {
    let mut path = key;
    loop {
        if let Some(doc) = docs.get(path).filter(|d| !d.is_empty()) {
            return doc.clone();
        }
        match path.rsplit_once('.') {
            Some((parent, _)) => path = parent,
            None => return String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_config(name: &str, text: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("thurm-settings-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.toml");
        std::fs::write(&config, text).unwrap();
        config
    }

    fn leaf_keys(table: &Table, prefix: &str, out: &mut BTreeSet<String>) {
        for (key, value) in table {
            let path = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            match value {
                Value::Table(child) => leaf_keys(child, &path, out),
                _ => {
                    out.insert(path);
                }
            }
        }
    }

    #[test]
    fn clearing_the_manifest_address_turns_installs_off_over_config_toml() {
        let dir = std::env::temp_dir().join(format!("thurm-ios-off-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.toml");
        std::fs::write(&config, "[ios]\nmanifest_url = \"https://a.example/m\"\n").unwrap();
        let shown = || {
            let view = view_at(&config);
            let rows = view["settings"].as_array().unwrap();
            let row = rows.iter().find(|r| r["key"] == "ios.manifest_url").unwrap();
            row["value"].clone()
        };
        assert_eq!(shown(), "https://a.example/m");
        set_at(&config, "ios.manifest_url", &Json::from("")).unwrap();
        assert_eq!(shown(), "");
        set_at(&config, "ios.manifest_url", &Json::Null).unwrap();
        assert_eq!(shown(), "https://a.example/m");
        assert!(set_at(&config, "ios.manifest_url", &Json::from("http://a.example/m")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_install_manifest_address_must_be_plain_https() {
        let ok = crate::validate_ios_manifest_url;
        assert!(ok("https://a.example:8443/m.plist").is_ok());
        for bad in [
            "http://a.example/m.plist",
            "https://",
            "https:///m",
            "https://a.example:abc/m",
            "https://a.example/m?x=1",
            "https://a.example/m#x",
            "https://user@a.example/m",
            "https://a.example/m m",
        ] {
            let why = ok(bad).unwrap_err();
            assert!(why.contains("manifest_url") && !why.contains("iroh"), "{bad}: {why}");
        }
    }

    #[test]
    fn schema_covers_default_config() {
        let defaults: Table = toml::from_str(DEFAULT_CONFIG_TOML).unwrap();
        let mut options = BTreeSet::new();
        leaf_keys(&defaults, "", &mut options);
        options.remove("config_version");
        for host_only in [
            "agents.launcher_allow_full_access",
            "agents.launcher_allow_remote_full_access",
            "agents.launcher_models",
        ] {
            options.remove(host_only);
        }
        let keys: Vec<String> = schema().into_iter().map(|s| s.key).collect();
        let unique: BTreeSet<&String> = keys.iter().collect();
        assert_eq!(unique.len(), keys.len(), "a key has two entries");
        for key in &options {
            assert!(
                keys.contains(key),
                "{key} is in default_config.toml but has no settings entry"
            );
        }
        let text = scan(DEFAULT_CONFIG_TOML);
        // Every option the file mentions, active or commented out, has an entry: except the
        // examples inside a table entry (`[[remote]]`'s fields) and the parts of an inline table.
        let tables: Vec<String> = schema()
            .into_iter()
            .filter(|s| s.kind == Kind::Table)
            .map(|s| s.key)
            .collect();
        for key in text.options.iter().filter(|k| {
            !matches!(
                k.as_str(),
                "config_version"
                    | "agents.launcher_allow_full_access"
                    | "agents.launcher_allow_remote_full_access"
                    | "agents.launcher_models"
            ) && !k.starts_with("agents.launcher_models.")
                && !k.starts_with("agents.acp.")
        }) {
            let documented = keys.contains(key)
                || keys.iter().any(|k| k.starts_with(&format!("{key}.")))
                || tables.iter().any(|t| key.starts_with(&format!("{t}.")));
            assert!(
                documented,
                "{key} is in default_config.toml but has no settings entry"
            );
        }
        for key in &keys {
            let parent = key.rsplit_once('.').map(|(p, _)| p);
            let in_file = text.options.contains(key)
                || text.present.contains(key)
                || parent.is_some_and(|p| text.options.contains(p));
            assert!(
                in_file,
                "{key} has a settings entry but is not in default_config.toml"
            );
        }
    }

    #[test]
    fn every_setting_is_an_option_of_the_config() {
        let defaults = serde_json::to_value(Config::default()).unwrap();
        for s in schema() {
            let path: Vec<&str> = s.key.split('.').collect();
            assert!(
                lookup_json(&defaults, &path).is_some(),
                "{} is not an option of Config",
                s.key
            );
        }
        assert!(schema().iter().all(|s| s.key != "config_version"));
    }

    #[test]
    fn values_are_written_to_the_overlay_as_their_kind() {
        let config = temp_config("write", DEFAULT_CONFIG_TOML);
        set_at(&config, "font.size", &json!(15)).unwrap();
        set_at(&config, "window.tab_style", &json!("native")).unwrap();
        set_at(
            &config,
            "colors.theme",
            &json!("light:catppuccin-latte,dark:catppuccin-mocha"),
        )
        .unwrap();
        set_at(&config, "font.fallback", &json!("SF Mono, Menlo")).unwrap();
        set_at(&config, "notifications.working.notify", &json!(true)).unwrap();
        set_at(&config, "colors.background", &json!("#101010")).unwrap();
        set_at(&config, "terminal.scroll_multiplier", &json!(2.5)).unwrap();
        let (cfg, warnings) = Config::load_with_warnings_from(&config).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.font.size, 15.0);
        assert_eq!(cfg.window.tab_style, crate::TabStyle::Native);
        assert_eq!(cfg.font.fallback, ["SF Mono", "Menlo"]);
        assert!(cfg.notifications.working.notify);
        assert_eq!(cfg.colors.background.as_deref(), Some("#101010"));
        assert_eq!(cfg.terminal.scroll_multiplier, 2.5);
        assert_eq!(cfg.theme_spec().light, "catppuccin-latte");

        for (key, value) in [
            ("font.size", json!("big")),
            ("font.size", json!(1000)),
            ("window.tab_style", json!("diagonal")),
            ("font.nope", json!(1)),
            ("colors.background", json!("red")),
            ("colors.theme", json!("no-such-theme")),
            ("keybindings", json!({})),
        ] {
            assert!(set_at(&config, key, &value).is_err(), "{key} = {value}");
        }
        set_at(&config, "font.size", &Json::Null).unwrap();
        let (cfg, _) = Config::load_with_warnings_from(&config).unwrap();
        assert_eq!(cfg.font.size, 16.0);
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            DEFAULT_CONFIG_TOML
        );
        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[test]
    fn numbers_are_saved_with_two_decimals() {
        let config = temp_config("decimals", DEFAULT_CONFIG_TOML);
        set_at(
            &config,
            "window.unfocused_split_dim",
            &json!(0.4302884615384616),
        )
        .unwrap();
        set_at(&config, "terminal.scroll_multiplier", &json!(1.006)).unwrap();
        let text = std::fs::read_to_string(overlay::path_beside(&config)).unwrap();
        assert!(text.contains("unfocused_split_dim = 0.43\n"), "{text}");
        assert!(text.contains("scroll_multiplier = 1.01\n"), "{text}");
        assert!(set_at(&config, "terminal.scroll_multiplier", &json!(0.005)).is_err());
        assert!(set_at(&config, "window.opacity", &json!(1.004)).is_err());
        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[test]
    fn view_says_where_each_value_comes_from() {
        let config = temp_config("view", "[font]\nsize = 14.0\n");
        set_at(&config, "font.family", &json!("Menlo")).unwrap();
        let view = view_at(&config);
        let find = |key: &str| {
            view["settings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["key"] == key)
                .unwrap()
                .clone()
        };
        assert_eq!(find("font.size")["source"], "file");
        assert_eq!(find("font.size")["value"], 14.0);
        assert_eq!(find("font.family")["source"], "overlay");
        assert_eq!(find("font.family")["value"], "Menlo");
        assert_eq!(find("font.ligatures")["source"], "default");
        assert_eq!(find("colors.theme")["default"], DEFAULT_THEME);
        assert_eq!(find("notifications.waiting.notify")["row"], "waiting");
        assert_eq!(find("notifications.waiting.notify")["column"], "notify");
        assert_eq!(find("window.tab_style")["options"], json!(TAB_STYLE));
        assert_eq!(find("window.opacity")["min"], 0.0);
        assert_eq!(find("font.size")["section"], "font");
        assert_eq!(view["overlay_exists"], true);
        assert_eq!(view["config_read_only"], false);
        assert!(view["error"].is_null());
        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[test]
    fn font_style_is_saved_and_shown() {
        let config = temp_config("style", "[font]\nfamily = \"Futura\"\n");
        set_at(&config, "font.style", &json!("Condensed Medium")).unwrap();
        let (cfg, warnings) = Config::load_with_warnings_from(&config).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.font.style.as_deref(), Some("Condensed Medium"));
        let view = view_at(&config);
        let style = view["settings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["key"] == "font.style")
            .unwrap();
        assert_eq!(style["kind"], "font_style");
        assert_eq!(style["value"], "Condensed Medium");
        assert!(style["default"].is_null());
        assert!(!style["doc"].as_str().unwrap().is_empty());
        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
        // The window's "Default" over config.toml's style: an empty style in the overlay.
        let config = temp_config("style_file", "[font]\nstyle = \"Condensed Medium\"\n");
        set_at(&config, "font.style", &json!("")).unwrap();
        let (cfg, _) = Config::load_with_warnings_from(&config).unwrap();
        assert_eq!(cfg.font.style.as_deref(), Some(""));
        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_notification_row_is_written_whole_or_not_at_all() {
        let config = temp_config("row", DEFAULT_CONFIG_TOML);
        assert!(set_at(&config, "notifications.waiting.sound", &json!(5)).is_err());
        assert!(set_at(&config, "notifications.waiting.typo", &json!(true)).is_err());
        assert!(
            !overlay::path_beside(&config).exists(),
            "a refused cell wrote something"
        );
        set_at(&config, "notifications.waiting.notify", &json!(false)).unwrap();
        let text = std::fs::read_to_string(overlay::path_beside(&config)).unwrap();
        assert!(
            text.contains("badge = true") && text.contains("sound = \"default\""),
            "{text}"
        );
        let (cfg, warnings) = Config::load_with_warnings_from(&config).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(!cfg.notifications.waiting.notify && cfg.notifications.waiting.badge);
        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_dropped_overlay_setting_is_not_shown_as_the_overlays() {
        let config = temp_config("dropped", "[font]\nsize = 14.0\n");
        std::fs::write(overlay::path_beside(&config), "[font]\nsize = 1.0\n").unwrap();
        let view = view_at(&config);
        let size = view["settings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["key"] == "font.size")
            .unwrap()
            .clone();
        assert_eq!(size["source"], "file");
        assert!(
            size["warning"].as_str().unwrap().contains("font.size"),
            "{size}"
        );
        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_notification_row_takes_only_null() {
        let config = temp_config("row-null", "");
        set_at(&config, "notifications.waiting.notify", &json!(false)).unwrap();
        let overlay = overlay::path_beside(&config);
        let before = std::fs::read_to_string(&overlay).unwrap();
        assert!(set_at(&config, "notifications.waiting", &json!({ "notify": true })).is_err());
        assert!(set_at(&config, "notifications.waiting", &json!(true)).is_err());
        assert_eq!(std::fs::read_to_string(&overlay).unwrap(), before);
        set_at(&config, "notifications.waiting", &Json::Null).unwrap();
        assert!(
            !std::fs::read_to_string(&overlay)
                .unwrap()
                .contains("waiting")
        );
        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_saved_notification_cell_shows_its_row_as_the_overlays() {
        let config = temp_config("row-source", "");
        set_at(&config, "notifications.waiting.sound", &json!("none")).unwrap();
        let view = view_at(&config);
        let sources: Vec<(String, String)> = view["settings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| {
                let key = s["key"].as_str()?;
                let state = key.strip_prefix("notifications.")?.split('.').next()?;
                (key.matches('.').count() == 2).then(|| {
                    (
                        state.to_owned(),
                        s["source"].as_str().unwrap_or("").to_owned(),
                    )
                })
            })
            .collect();
        assert!(sources.iter().any(|(state, _)| state == "waiting"));
        for (state, source) in &sources {
            let expected = if state == "waiting" {
                "overlay"
            } else {
                "default"
            };
            assert_eq!(source, expected, "{state}");
        }
        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[test]
    fn every_setting_has_a_comment_in_the_default_config() {
        let config = temp_config("docs", DEFAULT_CONFIG_TOML);
        let view = view_at(&config);
        let undocumented: Vec<&str> = view["settings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["doc"].as_str() == Some(""))
            .filter_map(|s| s["key"].as_str())
            .collect();
        assert!(
            undocumented.is_empty(),
            "no comment above: {undocumented:?}"
        );
        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[test]
    fn docs_come_from_the_comments_above_each_option() {
        let docs = scan(DEFAULT_CONFIG_TOML).docs;
        assert_eq!(
            doc_for(&docs, "font.ligatures"),
            "Programming ligatures (=>, !=, ->, ...). Needs a font that ships them."
        );
        assert!(doc_for(&docs, "notifications.working").starts_with("What an agent does"));
        assert!(doc_for(&docs, "remote").starts_with("Remote workspaces"));
    }

    #[test]
    fn keybindings_are_written_and_cleared_in_overlay() {
        let config = temp_config("keybindings", "[keybindings]\n\"cmd+t\" = \"split_right\"\n");
        set_keybinding_at(&config, "Ctrl+A > C", Some("new_tab")).unwrap();
        set_keybinding_at(&config, "cmd+.", Some("open_config")).unwrap();
        let (cfg, warnings) = Config::load_with_warnings_from(&config).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.keybindings.get("cmd+t").map(String::as_str), Some("split_right"));
        assert_eq!(cfg.keybindings.get("ctrl+a>c").map(String::as_str), Some("new_tab"));
        assert_eq!(cfg.keybindings.get("cmd+period").map(String::as_str), Some("open_config"));

        let view = view_at(&config);
        let kb = view["settings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["key"] == "keybindings")
            .unwrap();
        assert_eq!(kb["overlay_value"]["ctrl+a>c"], "new_tab");
        assert_eq!(kb["file_value"]["cmd+t"], "split_right");

        assert!(set_keybinding_at(&config, "ctrl+a>", Some("new_tab")).is_err());
        assert!(set_keybinding_at(&config, "ctrl+a>c", Some("")).is_err());

        set_keybinding_at(&config, "ctrl+a>c", None).unwrap();
        set_keybinding_at(&config, "cmd+period", None).unwrap();
        let (cfg, _) = Config::load_with_warnings_from(&config).unwrap();
        assert!(!cfg.keybindings.contains_key("ctrl+a>c"));
        assert!(!cfg.keybindings.contains_key("cmd+period"));
        let overlay_text = std::fs::read_to_string(overlay::path_beside(&config)).unwrap();
        assert!(!overlay_text.contains("keybindings"));
        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[test]
    fn view_at_is_stable_across_repeated_calls_with_cached_metadata() {
        let config = temp_config("cached-view", "[font]\nsize = 14.0\n");
        set_at(&config, "cursor.blink", &json!(true)).unwrap();
        let first = view_at(&config);
        let second = view_at(&config);
        assert_eq!(first, second);
        let items = first["settings"].as_array().unwrap();
        assert_eq!(items.len(), cached_schema().len());
        let blink = items.iter().find(|s| s["key"] == "cursor.blink").unwrap();
        assert_eq!(blink["source"], "overlay");
        assert_eq!(blink["default"], false);
        assert!(!blink["doc"].as_str().unwrap_or_default().is_empty());
        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }
}
