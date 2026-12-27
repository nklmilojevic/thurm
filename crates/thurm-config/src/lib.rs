//! Thurm configuration.
//!
//! Loaded from `$XDG_CONFIG_HOME/thurm/config.toml` (falling back to `~/.config/thurm/config.toml`
//! on every platform, macOS included, like most terminals). Every field has a default, so an
//! empty or missing file is a valid configuration.

mod agents;
mod agy;
mod edit;
pub mod hooks;
mod iroh;
mod keybindings;
mod load;
mod migrate;
mod notifications;
mod overlay;
mod paths;
#[cfg(unix)]
pub mod plugins;
mod policy;
mod programs;
pub mod project;
mod remote;
mod resume;
mod schema;
pub mod settings;
mod socket;
mod ssh_agent;
mod themes;
mod wireguard;

#[cfg(test)]
mod tests;

use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub use agents::{AgentDef, builtin_agents};
pub use edit::{
    config_read_only, edit_config, replace_file, replace_file_private, value_literal,
    with_setting, with_theme, write_setting, write_settings, write_theme,
};
pub use iroh::{
    IROH_MAX_LISTEN_PEERS, IROH_MAX_RELAY_URL_BYTES, IrohListenConfig, IrohListenPeerConfig,
    IrohRemoteTarget, validate_iroh_endpoint_id, validate_iroh_listen, validate_iroh_relay_url,
    validate_iroh_remote,
};
pub use keybindings::{
    ConflictKind, KeybindingConflict, MAX_SEQUENCE_STEPS, find_keybinding_conflicts,
    normalize_key_sequence, parse_chord, parse_key_sequence,
};
pub use load::{
    AiEndpointInfo, MAX_TRUSTED_URL_SCHEMES, is_blocked_url_scheme, is_loopback_host,
    normalize_trusted_url_schemes, set_session_theme, validate_ai_config, validate_ai_endpoint,
    validate_trusted_url_scheme,
};
#[cfg(test)]
use migrate::migrate_config;
pub use migrate::{DEFAULT_CONFIG_TOML, ensure_default_config};
pub use notifications::{NoticeState, NotificationConfig, StateNotice};
pub use paths::{
    command_with_user_path, config_dir, config_path, configure_command_path, daemon_id,
    expand_home, host_tool_dirs, mark_remote_added, plugins_dir, remote_added, remote_added_path,
    remote_dir, remote_socket_path, remote_state_path, resolved_git, resolved_path_env,
    resume_key_dir, state_dir, take_remote_added, themes_dir, which,
};
pub use overlay::save_agent_policy;
pub use policy::{
    AgentPolicyConfig, AgentPolicyRule, DEFAULT_POLICY_AUDIT_ENTRIES, MAX_POLICY_AUDIT_ENTRIES,
    MAX_POLICY_NAME_LEN, MAX_POLICY_PATTERN_LEN, MAX_POLICY_RULES, MAX_POLICY_SELECTOR_LIST_LEN,
    MIN_POLICY_AUDIT_ENTRIES, POLICY_REGEX_SIZE_LIMIT, PolicyAction, PolicyDefault,
    build_policy_regex, compile_glob_regex, compile_path_glob_regex,
};
pub use programs::{CATEGORIES, ProgramDef, builtin_programs, executable_name, identify, marks};
pub use remote::{
    ClipboardRead, DirectTransport, LOCAL_HOST, RemoteConfig, RemoteMode, TailnetTarget,
    edit_remotes, parse_remote_tailnet, validate_host_key_fingerprint, validate_identity_file_str,
    validate_mosh_ports, validate_mosh_server, validate_new_remote_name, validate_remote_icon,
    validate_remote_name, validate_remote_user, with_remote_added, with_remote_removed,
    with_remote_setting,
};
pub use resume::{
    FlagArity, FlagPiece, MAX_ENV_ALLOWLIST, MAX_ENV_NAME_LEN, MAX_ENV_TOTAL_BYTES,
    MAX_ENV_VALUE_BYTES, MAX_ENV_VARS, MAX_REPLACEMENT_TOKENS, MAX_RESUME_ARGV,
    MAX_RESUME_FLAG_LIST, ResumeProgramsMode, ResumeRule, builtin_resume_rules,
    filter_allowed_env, is_env_allowed, is_hard_denied_env, is_valid_env_name,
    is_valid_env_value, resolve_resume_rules, resume_rule_warnings, split_flag_token,
    tokenize_flag_arg, validate_env_pattern,
};
pub use schema::{
    AI_PROVIDERS, AgentDefaultView, AgentsConfig, AiConfig, AiProvider, AnimationSpeed,
    AppIconVisibility, ColorConfig, CommandBlockGutter, CommandBlockStickyHeader, CommandConfig,
    ConfigError, CursorConfig, CursorShader, CursorStyle, CustomUrlSchemesMode, EventHook,
    FontConfig, HookEvent, IosConfig, OptionAsAlt, Osc52Mode, PaddingExtend, PaneHeadersMode,
    PluginsConfig, ProgramsConfig, PushConfig, QuickTerminalConfig, QuickTerminalPosition,
    QuickTerminalScreen, QuitBehavior, SecurityConfig, SessionConfig, SshAgent, TabStyle,
    TailscaleConfig, TerminalAnchor, TerminalConfig, ToolbarVisibility, UpdateChannel,
    UpdatesConfig, WindowConfig, WindowMaterial, validate_ios_manifest_url,
};
pub use socket::TAILNET_DIAL_SOCKET;

/// Process-wide gate held across non-atomic close-on-exec descriptor creation (`openpty`,
/// fallback `pipe` + `fcntl(FD_CLOEXEC)`) and `Command::spawn` / `fork` calls so concurrent
/// subprocesses (including login-shell PATH probes) never inherit another caller's descriptor.
pub struct SpawnLock(std::sync::Mutex<()>);

impl SpawnLock {
    const fn new() -> Self {
        Self(std::sync::Mutex::new(()))
    }

    pub fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Shared process-spawn gate used by `thurm-config` and `thurm-daemon`.
pub static SPAWN_LOCK: SpawnLock = SpawnLock::new();
#[cfg(unix)]
pub use socket::{
    default_socket_dir, ensure_private_dir, peer_is_same_user, peer_may_use_daemon, peer_pid,
    peer_uid, private_dir_ok, socket_path, tailnet_dial_socket_path, unix_socket_pair,
};
#[cfg(unix)]
pub use ssh_agent::{
    SshAgentEnv, SshAgentError, expand_custom_socket_with_env, resolve_ssh_agent,
    resolve_ssh_agent_with_env, ssh_agent_candidates, verify_ssh_agent_socket,
};
pub use ssh_agent::{validate_concrete_socket_str, validate_ssh_agent_socket_str};
pub use themes::{
    DEFAULT_THEME, MAX_CUSTOM_THEME_NAME_LEN, Theme, ThemeInfo, ThemeSpec, builtin_theme,
    builtin_theme_names, custom_themes_in, is_own_theme, load_custom_theme_in, load_theme,
    parse_color, save_custom_theme, save_custom_theme_in, theme_list, validate_custom_theme_name,
};
pub use wireguard::{
    REDACTED_SENTINEL, RedactedSecret, WG_DEFAULT_KEEPALIVE_SECS, WG_DEFAULT_LISTEN_ADDR,
    WG_DEFAULT_LISTEN_PORT, WG_DEFAULT_MTU, WG_MAX_ALLOWED_IPS, WG_MAX_CONF_BYTES,
    WG_MAX_INTERFACE_ADDRESSES, WG_MAX_LISTEN_PEERS, WG_MAX_MTU, WG_MIN_MTU,
    WG_REDACTED_SENTINEL, WireGuardConfig, WireGuardListenConfig, WireGuardListenPeerConfig,
    parse_wg_quick_conf, remove_wireguard_profile, remove_wireguard_profile_force,
    upsert_wireguard_profile, upsert_wireguard_profile_with_validator, validate_wireguard_listen,
    validate_wireguard_name, validate_wireguard_profile,
};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Config {
    /// How many of the config migrations this file has had (see `MIGRATIONS`).
    pub config_version: usize,
    /// SSH agent used for remote connections (`system`, `1password`, `secretive`,
    /// `bitwarden`, `yubikey_agent`, `gpg_agent`, `custom`).
    pub ssh_agent: SshAgent,
    /// Custom SSH agent Unix socket path when `ssh_agent = "custom"` (supports leading `~/`).
    pub ssh_agent_socket: String,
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
    /// Installing iOS builds on a phone (`[ios]`).
    pub ios: IosConfig,
    /// Serving the daemon over Tailscale (`[tailscale]`).
    pub tailscale: TailscaleConfig,
    /// Named userspace WireGuard tunnel profiles (`[wireguard.<name>]`).
    pub wireguard: std::collections::BTreeMap<String, WireGuardConfig>,
    /// Direct userspace WireGuard daemon listener (`[wireguard.listen]`).
    pub wireguard_listen: WireGuardListenConfig,
    /// Peer-to-peer Iroh QUIC daemon listener (`[iroh.listen]`).
    pub iroh_listen: IrohListenConfig,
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

#[derive(Default)]
struct WireGuardSection {
    listen: WireGuardListenConfig,
    profiles: std::collections::BTreeMap<String, WireGuardConfig>,
}

impl<'de> Deserialize<'de> for WireGuardSection {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct WireGuardVisitor;

        impl<'de> Visitor<'de> for WireGuardVisitor {
            type Value = WireGuardSection;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a [wireguard] table")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut listen: Option<WireGuardListenConfig> = None;
                let mut profiles = std::collections::BTreeMap::new();
                while let Some(key) = map.next_key::<String>()? {
                    if key == "listen" {
                        if listen.is_some() {
                            return Err(serde::de::Error::duplicate_field("listen"));
                        }
                        listen = Some(map.next_value::<WireGuardListenConfig>()?);
                    } else {
                        if profiles.contains_key(&key) {
                            return Err(serde::de::Error::custom(format!(
                                "duplicate wireguard profile {key:?}"
                            )));
                        }
                        profiles.insert(key, map.next_value::<WireGuardConfig>()?);
                    }
                }
                Ok(WireGuardSection {
                    listen: listen.unwrap_or_default(),
                    profiles,
                })
            }
        }

        deserializer.deserialize_map(WireGuardVisitor)
    }
}

struct WireGuardSectionRef<'a> {
    listen: &'a WireGuardListenConfig,
    profiles: &'a std::collections::BTreeMap<String, WireGuardConfig>,
}

impl Serialize for WireGuardSectionRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(1 + self.profiles.len()))?;
        map.serialize_entry("listen", self.listen)?;
        for (name, profile) in self.profiles {
            map.serialize_entry(name, profile)?;
        }
        map.end()
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct IrohSection {
    listen: IrohListenConfig,
}

#[derive(Serialize)]
struct IrohSectionRef<'a> {
    listen: &'a IrohListenConfig,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ConfigWire {
    config_version: usize,
    ssh_agent: SshAgent,
    ssh_agent_socket: String,
    font: FontConfig,
    window: WindowConfig,
    cursor: CursorConfig,
    colors: ColorConfig,
    terminal: TerminalConfig,
    session: SessionConfig,
    security: SecurityConfig,
    notifications: NotificationConfig,
    agents: AgentsConfig,
    programs: ProgramsConfig,
    ai: AiConfig,
    updates: UpdatesConfig,
    quick_terminal: QuickTerminalConfig,
    push: PushConfig,
    ios: IosConfig,
    tailscale: TailscaleConfig,
    wireguard: WireGuardSection,
    iroh: IrohSection,
    plugins: PluginsConfig,
    keybindings: std::collections::BTreeMap<String, String>,
    commands: Vec<CommandConfig>,
    on: Vec<EventHook>,
    remote: Vec<RemoteConfig>,
}

#[derive(Serialize)]
struct ConfigWireRef<'a> {
    config_version: usize,
    ssh_agent: &'a SshAgent,
    ssh_agent_socket: &'a String,
    font: &'a FontConfig,
    window: &'a WindowConfig,
    cursor: &'a CursorConfig,
    colors: &'a ColorConfig,
    terminal: &'a TerminalConfig,
    session: &'a SessionConfig,
    security: &'a SecurityConfig,
    notifications: &'a NotificationConfig,
    agents: &'a AgentsConfig,
    programs: &'a ProgramsConfig,
    ai: &'a AiConfig,
    updates: &'a UpdatesConfig,
    quick_terminal: &'a QuickTerminalConfig,
    push: &'a PushConfig,
    ios: &'a IosConfig,
    tailscale: &'a TailscaleConfig,
    wireguard: WireGuardSectionRef<'a>,
    iroh: IrohSectionRef<'a>,
    plugins: &'a PluginsConfig,
    keybindings: &'a std::collections::BTreeMap<String, String>,
    commands: &'a Vec<CommandConfig>,
    on: &'a Vec<EventHook>,
    remote: &'a Vec<RemoteConfig>,
}

impl Serialize for Config {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ConfigWireRef {
            config_version: self.config_version,
            ssh_agent: &self.ssh_agent,
            ssh_agent_socket: &self.ssh_agent_socket,
            font: &self.font,
            window: &self.window,
            cursor: &self.cursor,
            colors: &self.colors,
            terminal: &self.terminal,
            session: &self.session,
            security: &self.security,
            notifications: &self.notifications,
            agents: &self.agents,
            programs: &self.programs,
            ai: &self.ai,
            updates: &self.updates,
            quick_terminal: &self.quick_terminal,
            push: &self.push,
            ios: &self.ios,
            tailscale: &self.tailscale,
            wireguard: WireGuardSectionRef {
                listen: &self.wireguard_listen,
                profiles: &self.wireguard,
            },
            iroh: IrohSectionRef {
                listen: &self.iroh_listen,
            },
            plugins: &self.plugins,
            keybindings: &self.keybindings,
            commands: &self.commands,
            on: &self.on,
            remote: &self.remote,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Config {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let w = ConfigWire::deserialize(deserializer)?;
        Ok(Self {
            config_version: w.config_version,
            ssh_agent: w.ssh_agent,
            ssh_agent_socket: w.ssh_agent_socket,
            font: w.font,
            window: w.window,
            cursor: w.cursor,
            colors: w.colors,
            terminal: w.terminal,
            session: w.session,
            security: w.security,
            notifications: w.notifications,
            agents: w.agents,
            programs: w.programs,
            ai: w.ai,
            updates: w.updates,
            quick_terminal: w.quick_terminal,
            push: w.push,
            ios: w.ios,
            tailscale: w.tailscale,
            wireguard: w.wireguard.profiles,
            wireguard_listen: w.wireguard.listen,
            iroh_listen: w.iroh.listen,
            plugins: w.plugins,
            keybindings: w.keybindings,
            commands: w.commands,
            on: w.on,
            remote: w.remote,
        })
    }
}

impl Config {
    pub fn remote(&self, name: &str) -> Option<&RemoteConfig> {
        self.remote.iter().find(|r| r.name == name)
    }

    pub fn wireguard(&self, name: &str) -> Option<&WireGuardConfig> {
        self.wireguard.get(name)
    }

    pub fn command(&self, name: &str) -> Option<&CommandConfig> {
        self.commands.iter().find(|c| c.name == name)
    }

    /// The `[[on]]` hooks for `event`.
    pub fn hooks(&self, event: HookEvent) -> impl Iterator<Item = &EventHook> {
        self.on.iter().filter(move |h| h.event() == Some(event))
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
        resolve_resume_rules(
            self.session.resume_default_rules,
            &self.session.resume_rules,
        )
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
