use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::agents::AgentDef;
use crate::notifications::NoticeState;
use crate::policy::AgentPolicyConfig;
use crate::programs::ProgramDef;
use crate::resume::{ResumeProgramsMode, ResumeRule};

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
    Automatic,
}

/// How split pane header strips are shown (`[window] pane_headers`).
///
/// Accepts legacy booleans (`true` -> `always`, `false` -> `hidden`) when deserializing
/// existing config files.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum PaneHeadersMode {
    #[default]
    Always,
    Hover,
    Hidden,
}

impl<'de> serde::Deserialize<'de> for PaneHeadersMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = PaneHeadersMode;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("`always`, `hover`, `hidden`, or a boolean")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(if v {
                    PaneHeadersMode::Always
                } else {
                    PaneHeadersMode::Hidden
                })
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                match v {
                    "always" => Ok(PaneHeadersMode::Always),
                    "hover" => Ok(PaneHeadersMode::Hover),
                    "hidden" => Ok(PaneHeadersMode::Hidden),
                    _ => Err(E::unknown_variant(v, &["always", "hover", "hidden"])),
                }
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// How the top toolbar / tab strip is shown (`[window] toolbar_visibility`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ToolbarVisibility {
    #[default]
    Always,
    Hover,
    Hidden,
}

/// Vertical anchor for primary-screen terminal output (`[terminal] terminal_anchor`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum TerminalAnchor {
    #[default]
    Top,
    Bottom,
}

/// How command block left gutter rails are shown (`[terminal] command_blocks_gutter`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum CommandBlockGutter {
    #[default]
    Quiet,
    Always,
    Off,
}

/// How the sticky command header docks at the top edge (`[terminal] command_blocks_sticky_header`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum CommandBlockStickyHeader {
    #[default]
    Scrollback,
    Always,
    Off,
}

/// Whether edge cells' background colors extend into window padding.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum PaddingExtend {
    Off,
    #[default]
    Automatic,
    Always,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum AppIconVisibility {
    #[default]
    DockOnly,
    DockAndMenuBar,
    MenuBarOnly,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct WindowConfig {
    pub padding_x: f64,
    pub padding_y: f64,
    /// Extend edge-cell backgrounds into padding (`off`, `automatic` in alt-screen, or `always`).
    pub padding_extend: PaddingExtend,
    /// Tint split pane headers to match the top-edge program background while padding extends.
    pub program_header_color: bool,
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
    /// Where Thurm shows its app icon on macOS (`dock_only`, `dock_and_menu_bar`, `menu_bar_only`).
    pub app_icon_visibility: AppIconVisibility,
    /// Dim unfocused split panes (0 = off, 1 = fully).
    pub unfocused_split_dim: f64,
    /// Outline the focused split pane in the theme's accent color.
    pub active_pane_border: bool,
    /// Rebalance a tab's splits (as View > Equalize Splits does) when a pane opens or closes.
    pub auto_balance: bool,
    /// Show the per-pane header strip with agent status in splits (`always`, `hover`, or `hidden`).
    pub pane_headers: PaneHeadersMode,
    /// Show the top toolbar and tab strip (`always`, `hover`, or `hidden`).
    pub toolbar_visibility: ToolbarVisibility,
    /// Space between split panes (and around them) when pane headers show, in points.
    pub pane_gap: f64,
    /// Focus a split pane automatically when the mouse pointer moves into it.
    pub focus_follows_mouse: bool,
    /// Allow trackpad pinch gestures to zoom the terminal font size.
    pub pinch_to_zoom: bool,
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
    /// Show what is left of the Antigravity (`agy`) subscription limits at the bottom of the sidebar.
    pub sidebar_usage_agy: bool,
    pub mouse_navigation_buttons: bool,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            padding_x: 8.0,
            padding_y: 6.0,
            padding_extend: PaddingExtend::Automatic,
            program_header_color: false,
            opacity: 1.0,
            blur: 0,
            material: WindowMaterial::Theme,
            option_as_alt: OptionAsAlt::None,
            columns: 110,
            rows: 32,
            confirm_close: true,
            quit_after_last_window: false,
            app_icon_visibility: AppIconVisibility::DockOnly,
            unfocused_split_dim: 0.25,
            active_pane_border: false,
            auto_balance: true,
            pane_headers: PaneHeadersMode::Always,
            toolbar_visibility: ToolbarVisibility::Always,
            pane_gap: 6.0,
            focus_follows_mouse: false,
            pinch_to_zoom: true,
            animation_speed: AnimationSpeed::Normal,
            tab_style: TabStyle::Sidebar,
            sidebar_width: 240.0,
            sidebar_group_by_repo: true,
            sidebar_all_workspaces: false,
            sidebar_by_host: true,
            sidebar_host: String::new(),
            sidebar_active_only: false,
            sidebar_compact: true,
            sidebar_agents: false,
            sidebar_agent_rows: 5,
            sidebar_usage_claude: false,
            sidebar_usage_codex: false,
            sidebar_usage_agy: false,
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

/// Built-in cursor trail shader preset (`[cursor] shader`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CursorShader {
    #[default]
    None,
    Warp,
    Sweep,
    Comet,
    Blaze,
    BlazeTapered,
    BlazeNoTrail,
    Rainbow,
    Gradient,
    Frozen,
}

pub const DEFAULT_CURSOR_SHADER_MIN_DISTANCE: u32 = 2;
pub const MAX_CURSOR_SHADER_MIN_DISTANCE: u32 = 1000;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct CursorConfig {
    pub style: CursorStyle,
    pub blink: bool,
    /// Beam / underline thickness in points.
    pub thickness: f64,
    /// Built-in cursor trail shader preset (`"none"`, `"warp"`, `"sweep"`, `"comet"`,
    /// `"blaze"`, `"blaze_tapered"`, `"blaze_no_trail"`, `"rainbow"`, `"gradient"`, `"frozen"`).
    pub shader: CursorShader,
    /// Optional path to a custom Shadertoy-compatible GLSL fragment shader (overrides `shader`
    /// when non-empty and valid; falls back to `"none"` on read or compile errors).
    pub shader_custom_path: String,
    /// Minimum same-line horizontal cursor movement (in cells) required to trigger the cursor
    /// trail shader (`0` animates every move; vertical and cross-pane moves always animate).
    pub shader_min_distance: u32,
}

impl Default for CursorConfig {
    fn default() -> Self {
        Self {
            style: CursorStyle::Block,
            blink: false,
            thickness: 2.0,
            shader: CursorShader::None,
            shader_custom_path: String::new(),
            shader_min_distance: DEFAULT_CURSOR_SHADER_MIN_DISTANCE,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct ColorConfig {
    /// Built-in theme name or path to a TOML theme file, or `light:NAME,dark:NAME` to follow
    /// the system appearance (see [`crate::ThemeSpec`]).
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
    /// Blend text glyphs in linear color space with perceptual luminance correction.
    pub linear_blending: bool,
    /// Theme neutral terminal and process icon tiles to match the active color theme.
    pub theme_icons: bool,
}

impl Default for ColorConfig {
    fn default() -> Self {
        Self {
            theme: None,
            foreground: None,
            background: None,
            cursor: None,
            cursor_text: None,
            selection_foreground: None,
            selection_background: None,
            palette: Vec::new(),
            bold_is_bright: false,
            improve_contrast: false,
            theme_palette: false,
            blend_backgrounds: false,
            display_p3: false,
            linear_blending: false,
            theme_icons: true,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum CustomUrlSchemesMode {
    #[default]
    Ask,
    Always,
    Never,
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
    /// Corner radius in points for text selection highlights (0 = square).
    pub selection_corner_radius: f64,
    /// Briefly sweep a specular highlight across selected text when copied.
    pub copy_pulse: bool,
    /// Lines scrolled per line of wheel/trackpad movement (1 for mouse-reporting and
    /// alternate-screen apps).
    pub scroll_multiplier: f64,
    /// Trackpad scrolling moves the scrollback by fractions of a line.
    pub smooth_scroll: bool,
    /// Smoothly animate reflowed rows and cross-fade from the previous frame during resize.
    pub smooth_resize: bool,
    /// Tab at a shell prompt shows Thurm's completion menu (commands, flags with descriptions,
    /// paths); Tab goes to the shell when there is nothing to offer.
    pub tab_completion: bool,
    /// Policy for opening custom URL schemes (`vscode://`, `obsidian://`, …) from terminal links.
    pub custom_url_schemes: CustomUrlSchemesMode,
    /// Custom URL schemes allowed without prompting even when `custom_url_schemes = "ask"`.
    pub trusted_url_schemes: Vec<String>,
    /// Where primary-screen output anchors when fewer lines are used (`top` or `bottom`).
    pub terminal_anchor: TerminalAnchor,
    /// When command block left gutter rails are shown (`quiet`, `always`, or `off`).
    pub command_blocks_gutter: CommandBlockGutter,
    /// When the sticky command header docks at the top edge (`scrollback`, `always`, or `off`).
    pub command_blocks_sticky_header: CommandBlockStickyHeader,
    /// Show right-aligned duration and exit-code badges on finished command prompt rows.
    pub command_blocks_badges: bool,
    /// Enable declarative command lenses over finished OSC 133 command blocks.
    pub command_lenses: bool,
    /// Lens IDs disabled by the user (e.g. `["files.ls", "search.rg"]`).
    pub disabled_lenses: Vec<String>,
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
            selection_corner_radius: 3.0,
            copy_pulse: true,
            scroll_multiplier: 3.0,
            smooth_scroll: true,
            smooth_resize: true,
            tab_completion: true,
            custom_url_schemes: CustomUrlSchemesMode::Ask,
            trusted_url_schemes: Vec::new(),
            terminal_anchor: TerminalAnchor::Top,
            command_blocks_gutter: CommandBlockGutter::Quiet,
            command_blocks_sticky_header: CommandBlockStickyHeader::Scrollback,
            command_blocks_badges: true,
            command_lenses: true,
            disabled_lenses: Vec::new(),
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

pub const DEFAULT_PERSIST_SCROLLBACK_TTL_SECS: u64 = 86_400;
pub const MAX_PERSIST_SCROLLBACK_TTL_SECS: u64 = 2_592_000;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct SessionConfig {
    /// Save layout, cwd and agents to disk and restore them after a reboot. Scrollback stays in
    /// memory unless `persist_scrollback_encrypted` is enabled.
    pub persist: bool,
    /// Opt-in: encrypt pane scrollback with a Keychain/keyring key so it survives reboots.
    /// Plaintext scrollback is never written to disk.
    pub persist_scrollback_encrypted: bool,
    /// Lifetime in seconds for encrypted persistent scrollback on disk (0 = disabled, max
    /// 2592000).
    pub persist_scrollback_ttl_secs: u64,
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
    /// Allow resuming programs whose rule enables foreground process detection (`detect = true`)
    /// even when they did not emit an OSC 7577 report.
    pub resume_detect_foreground: bool,
    /// User trust rules for OSC 7577 program resume (`[[session.resume_rules]]`).
    pub resume_rules: Vec<ResumeRule>,
    /// Exit the daemon this many seconds after the last pane closed (0 = never).
    pub daemon_idle_exit_secs: u64,
    /// Park idle detached panes and suspend scrollback to encrypted temp files after this many
    /// seconds without activity (0 = never, max 86400).
    pub idle_suspend_secs: u64,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            persist: true,
            persist_scrollback_encrypted: false,
            persist_scrollback_ttl_secs: DEFAULT_PERSIST_SCROLLBACK_TTL_SECS,
            scrollback_lines: 4000,
            snapshot_interval_secs: 15,
            quit: QuitBehavior::Detach,
            resume_agents: true,
            resume_programs: ResumeProgramsMode::Rules,
            resume_default_rules: true,
            resume_detect_foreground: true,
            resume_rules: Vec::new(),
            daemon_idle_exit_secs: 0,
            idle_suspend_secs: 1800,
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

/// Default view mode for panes running a supported coding agent (`[agents] default_view`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum AgentDefaultView {
    #[default]
    Terminal,
    Chat,
}

/// Default, minimum, and maximum typing-pause delay (ms) before Bring-to-the-Middle surfaces
/// a waiting agent card.
pub const DEFAULT_BRING_TO_MIDDLE_PAUSE_MS: u64 = 800;
pub const MIN_BRING_TO_MIDDLE_PAUSE_MS: u64 = 200;
pub const MAX_BRING_TO_MIDDLE_PAUSE_MS: u64 = 5000;

fn deserialize_bring_to_middle_pause_ms<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct PauseMsVisitor;

    impl serde::de::Visitor<'_> for PauseMsVisitor {
        type Value = u64;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an integer delay in milliseconds")
        }

        fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
            Ok(value.clamp(
                MIN_BRING_TO_MIDDLE_PAUSE_MS as i64,
                MAX_BRING_TO_MIDDLE_PAUSE_MS as i64,
            ) as u64)
        }

        fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
            Ok(value.clamp(MIN_BRING_TO_MIDDLE_PAUSE_MS, MAX_BRING_TO_MIDDLE_PAUSE_MS))
        }
    }

    deserializer.deserialize_any(PauseMsVisitor)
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
    /// Default view for panes running a supported coding agent (`terminal` or `chat`).
    pub default_view: AgentDefaultView,
    /// Bring background waiting agent prompts into an overlay stack after a typing pause.
    pub bring_to_middle: bool,
    /// Milliseconds after the last keystroke before Bring-to-the-Middle surfaces a newly waiting
    /// agent card (clamped to `200..=5000`).
    #[serde(deserialize_with = "deserialize_bring_to_middle_pause_ms")]
    pub bring_to_middle_pause_ms: u64,
    /// Sort minimized floating pane chips by operational urgency.
    pub parked_urgency_sort: bool,
    /// Additional / overriding agent definitions.
    pub define: Vec<AgentDef>,
    /// Launch presets shown in the command palette. Defaults to the installed built-ins.
    pub presets: Vec<thurm_proto::AgentPreset>,
    /// Add Thurm's status hooks to an agent's settings when it is launched without them
    /// (`thurm hooks install` does the same by hand).
    pub install_hooks: bool,
    /// Declarative permission policy for coding agents (`[agents.policy]`).
    #[serde(default)]
    pub policy: AgentPolicyConfig,
    /// Allow launching agents in `full_access` mode (bypassing approval prompts / sandboxes)
    /// via the in-chat agent launcher. Disabled by default (fail closed); host-only protected key.
    #[serde(default)]
    pub launcher_allow_full_access: bool,
    /// Allow remote callers (Tailscale, WireGuard, Iroh, mobile/passive UI) to request
    /// `full_access` mode via the in-chat agent launcher (also requires
    /// `launcher_allow_full_access = true`). Disabled by default (fail closed); host-only
    /// protected key.
    #[serde(default)]
    pub launcher_allow_remote_full_access: bool,
    /// Optional per-provider model IDs to suggest in launcher discovery. This list does not
    /// restrict the model IDs accepted on launch. With no nonempty list for a provider, discovery
    /// uses the built-in suggestions for that provider.
    #[serde(default)]
    pub launcher_models: std::collections::BTreeMap<String, Vec<String>>,
    /// Optional ACP (Agent Client Protocol) chat backend settings (`[agents.acp]`).
    /// Host-only protected key (`config.toml` only; ignored in `settings.toml`).
    #[serde(default)]
    pub acp: AcpConfig,
}

impl Default for AgentsConfig {
    fn default() -> Self {
        Self {
            detect: true,
            idle_after_ms: 1500,
            session_titles: true,
            default_view: AgentDefaultView::Terminal,
            bring_to_middle: true,
            bring_to_middle_pause_ms: DEFAULT_BRING_TO_MIDDLE_PAUSE_MS,
            parked_urgency_sort: true,
            define: Vec::new(),
            presets: Vec::new(),
            install_hooks: true,
            policy: AgentPolicyConfig::default(),
            launcher_allow_full_access: false,
            launcher_allow_remote_full_access: false,
            launcher_models: std::collections::BTreeMap::new(),
            acp: AcpConfig::default(),
        }
    }
}

/// Built-in ACP agent IDs (mirrors `thurm_acp::catalog::BUILTINS`).
pub const BUILTIN_ACP_AGENT_IDS: &[&str] = &["claude", "codex", "copilot", "agy"];

/// Optional ACP (Agent Client Protocol) agent chat settings (`[agents.acp]`).
/// Host-only protected key (`config.toml` only; ignored in `settings.toml`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct AcpConfig {
    /// Opt-in shell interception: when true, interactive `claude`/`codex`/`copilot`/`agy`
    /// invocations in Thurm shells with shell integration enabled route through ACP chat.
    pub auto_intercept: bool,
    /// Built-in agent CLI names to keep in their native TUI even when `auto_intercept` is true.
    pub keep_tui: Vec<String>,
    /// User-defined custom ACP agents (`[[agents.acp.custom]]`).
    /// Each entry's `id` must be non-empty, unique, and must not collide with
    /// [`BUILTIN_ACP_AGENT_IDS`].
    pub custom: Vec<CustomAcpAgent>,
}

impl AcpConfig {
    /// Returns warnings for `[[agents.acp.custom]]` entries that cannot be selected or launched
    /// (empty ID, built-in ID collision, duplicate ID, or empty program).
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (idx, agent) in self.custom.iter().enumerate() {
            let id = agent.id.as_str();
            if id.trim().is_empty() {
                warnings.push(format!(
                    "agents.acp.custom[{idx}]: empty id cannot be selected"
                ));
            } else if BUILTIN_ACP_AGENT_IDS.contains(&id) {
                warnings.push(format!(
                    "agents.acp.custom[{idx}]: id {id:?} collides with built-in ACP agent and cannot be selected"
                ));
            } else if !seen.insert(id) {
                warnings.push(format!(
                    "agents.acp.custom[{idx}]: duplicate id {id:?} is shadowed by an earlier custom ACP agent and cannot be selected"
                ));
            }
            if agent.program.trim().is_empty() {
                warnings.push(format!(
                    "agents.acp.custom[{idx}] ({id:?}): empty program cannot be launched"
                ));
            }
        }
        warnings
    }
}

/// A custom stdio ACP agent defined in `[agents.acp.custom]`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct CustomAcpAgent {
    pub id: String,
    pub name: String,
    pub program: String,
    pub args: Vec<String>,
    pub env: std::collections::BTreeMap<String, String>,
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
    /// Delegate Cmd+D / Cmd+Shift+D splits to Neovim when focused inside a `thurm-nvim` pane.
    pub nvim_split_delegation: bool,
    /// Additional / overriding program definitions.
    pub define: Vec<ProgramDef>,
}

impl Default for ProgramsConfig {
    fn default() -> Self {
        Self {
            detect: true,
            names: true,
            nvim_split_delegation: true,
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

/// Supported AI backend providers (`[ai] provider`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum AiProvider {
    /// On-device Apple Intelligence model (macOS 26+, Apple silicon).
    #[default]
    Apple,
    /// Local or remote Ollama `/api/chat` server.
    Ollama,
    /// Local or remote MLX LM `/v1/chat/completions` server.
    Mlx,
    /// Any OpenAI-compatible `/v1/chat/completions` endpoint.
    OpenaiCompatible,
}

impl AiProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Apple => "apple",
            Self::Ollama => "ollama",
            Self::Mlx => "mlx",
            Self::OpenaiCompatible => "openai_compatible",
        }
    }
}

/// Valid string values for `ai.provider`, matching [`AiProvider`].
pub const AI_PROVIDERS: &[&str] = &["apple", "ollama", "mlx", "openai_compatible"];

/// AI features for agent tab titles, waiting detection, notification summaries, and command
/// explanations (`[ai]`). Opt-in: `enabled` turns the features below on.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct AiConfig {
    pub enabled: bool,
    /// Backend provider: `apple` (default, on-device), `ollama`, `mlx`, or `openai_compatible`.
    pub provider: AiProvider,
    /// Base URL for HTTP providers (default: `http://127.0.0.1:11434` for `ollama`,
    /// `http://127.0.0.1:8080` for `mlx`, required for `openai_compatible`).
    pub endpoint: String,
    /// Model identifier for HTTP providers (e.g. `llama3.2`, `gpt-4o-mini`).
    pub model: String,
    /// Optional inline API key for HTTP providers (prefer `api_key_env`).
    pub api_key: Option<crate::wireguard::RedactedSecret>,
    /// Environment variable name holding the API key for HTTP providers.
    pub api_key_env: String,
    /// HTTP request timeout in seconds (`1..=120`, default `30`).
    pub timeout_secs: u32,
    /// Allow sending terminal/agent text to non-loopback endpoints (requires `https://`).
    pub allow_remote_send: bool,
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
            provider: AiProvider::Apple,
            endpoint: String::new(),
            model: String::new(),
            api_key: None,
            api_key_env: String::new(),
            timeout_secs: 30,
            allow_remote_send: false,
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

/// Push notifications to paired phones. While `enabled` is true, any authenticated paired
/// phone may register its HTTPS push relay with the daemon (`RegisterPushDevice`); setting
/// `relay` (and optional `code`) is only needed to advertise a custom relay in pairing codes
/// or trust a local HTTP loopback relay.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct PushConfig {
    /// Allow paired phones to register for agent push notifications and Live Activity updates.
    pub enabled: bool,
    /// Optional custom push relay URL, e.g. `https://push.example.net`.
    pub relay: String,
    /// Optional registration code the custom relay asks of new devices (put in the pairing code).
    pub code: String,
}

impl Default for PushConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            relay: String::new(),
            code: String::new(),
        }
    }
}

/// Installing iOS builds on a phone from anywhere (`thurm ios`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct IosConfig {
    /// `https://` address that answers with an install manifest for the build in its query. iOS
    /// refuses a manifest the phone serves itself, so it must be on another host. Empty: off.
    pub manifest_url: String,
    /// Loopback port of the install pages. Another free port is used while it is taken.
    pub port: u16,
}

/// Checks `[ios] manifest_url`: an `https://` address without a query, since the install page
/// adds its own.
pub fn validate_ios_manifest_url(raw: &str) -> Result<String, String> {
    crate::validate_iroh_relay_url(raw.trim())
        .map_err(|e| e.replace("iroh relay_url", "manifest_url"))
}

impl Default for IosConfig {
    fn default() -> Self {
        IosConfig {
            manifest_url: String::new(),
            port: 47811,
        }
    }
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
    /// Optional explicit `https://` relay and discovery origins added to the browser client's
    /// Content-Security-Policy `connect-src` when serving `#iroh=` connections. Empty preserves
    /// the strict same-origin WebSocket-only policy.
    pub web_iroh_connect_origins: Vec<String>,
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
            web_iroh_connect_origins: Vec::new(),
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
    /// Quietly install a downloaded update and relaunch when Thurm is idle in the background.
    pub quiet_update_relaunch: bool,
}

impl Default for UpdatesConfig {
    fn default() -> Self {
        Self {
            channel: UpdateChannel::Auto,
            check_automatically: true,
            download_automatically: false,
            quiet_update_relaunch: false,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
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

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum QuickTerminalPosition {
    #[default]
    Top,
    Bottom,
    Left,
    Right,
    Center,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum QuickTerminalScreen {
    /// The screen with the mouse pointer.
    #[default]
    Mouse,
    /// The screen with the menu bar.
    Main,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SshAgent {
    /// Respect `$SSH_AUTH_SOCK` and `~/.ssh/config` `IdentityAgent`.
    #[default]
    System,
    #[serde(rename = "1password")]
    OnePassword,
    Secretive,
    Bitwarden,
    YubikeyAgent,
    GpgAgent,
    Custom,
}

impl SshAgent {
    pub const ALL: [Self; 7] = [
        Self::System,
        Self::OnePassword,
        Self::Secretive,
        Self::Bitwarden,
        Self::YubikeyAgent,
        Self::GpgAgent,
        Self::Custom,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::OnePassword => "1password",
            Self::Secretive => "secretive",
            Self::Bitwarden => "bitwarden",
            Self::YubikeyAgent => "yubikey_agent",
            Self::GpgAgent => "gpg_agent",
            Self::Custom => "custom",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::OnePassword => "1Password",
            Self::Secretive => "Secretive",
            Self::Bitwarden => "Bitwarden",
            Self::YubikeyAgent => "YubiKey Agent",
            Self::GpgAgent => "GPG Agent",
            Self::Custom => "Custom",
        }
    }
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

#[cfg(test)]
mod acp_schema_tests {
    use super::*;

    #[test]
    fn custom_acp_agent_warnings_flag_unselectable_ids_and_empty_program() {
        let valid = AcpConfig {
            custom: vec![CustomAcpAgent {
                id: "my-agent".into(),
                name: "My Agent".into(),
                program: "my-acp".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(valid.warnings().is_empty());

        let bad = AcpConfig {
            custom: vec![
                CustomAcpAgent {
                    id: "  ".into(),
                    program: "a".into(),
                    ..Default::default()
                },
                CustomAcpAgent {
                    id: "claude".into(),
                    program: "my-claude-acp".into(),
                    ..Default::default()
                },
                CustomAcpAgent {
                    id: "dup".into(),
                    program: "first".into(),
                    ..Default::default()
                },
                CustomAcpAgent {
                    id: "dup".into(),
                    program: "second".into(),
                    ..Default::default()
                },
                CustomAcpAgent {
                    id: "no-prog".into(),
                    program: " ".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let warnings = bad.warnings();
        assert_eq!(warnings.len(), 4, "{warnings:?}");
        assert!(warnings[0].contains("empty id"));
        assert!(warnings[1].contains("collides with built-in"));
        assert!(warnings[2].contains("duplicate id"));
        assert!(warnings[3].contains("empty program"));
    }
}
