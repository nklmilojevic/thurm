use super::*;

#[test]
fn retired_agents_panel_settings_load_quietly() {
    let (c, warnings) =
        Config::parse_with_warnings("[window]\nsidebar_agents = true\nsidebar_agent_rows = 500\n")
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
fn empty_is_default() {
    assert_eq!(Config::parse("").unwrap(), Config::default());
}

#[test]
fn update_settings() {
    assert_eq!(Config::default().updates.channel, UpdateChannel::Auto);
    let c = Config::parse("[updates]\nchannel = \"tip\"\ndownload_automatically = true").unwrap();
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
    assert!(c.colors.theme_icons);
}

#[test]
fn theme_icons_defaults_true_and_can_be_disabled() {
    assert!(Config::default().colors.theme_icons);
    assert!(Config::parse("").unwrap().colors.theme_icons);
    let disabled = Config::parse("[colors]\ntheme_icons = false\n").unwrap();
    assert!(!disabled.colors.theme_icons);
    let edited = with_setting(DEFAULT_CONFIG_TOML, "colors.theme_icons", "false").unwrap();
    assert!(!Config::parse(&edited).unwrap().colors.theme_icons);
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
    assert_eq!(
        Config::parse(&out).unwrap().window.material,
        WindowMaterial::Modern
    );
    assert!(with_setting(&out, "window.material", "\"glass\"").is_err());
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
    struct ResetSessionTheme(std::path::PathBuf);
    impl Drop for ResetSessionTheme {
        fn drop(&mut self) {
            set_session_theme(None);
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "thurm-session-theme-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _guard = ResetSessionTheme(dir.clone());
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
fn renderer_polish_settings_defaults_parse_and_roundtrip() {
    let def = Config::default();
    assert_eq!(def.window.padding_extend, PaddingExtend::Automatic);
    assert!(!def.window.program_header_color);
    assert!(!def.colors.linear_blending);
    assert_eq!(def.terminal.selection_corner_radius, 3.0);
    assert!(def.terminal.copy_pulse);

    let shipped = Config::parse_strict(DEFAULT_CONFIG_TOML).unwrap();
    assert_eq!(Config { config_version: 0, ..shipped }, def);

    for (raw, expected) in [
        ("off", PaddingExtend::Off),
        ("automatic", PaddingExtend::Automatic),
        ("always", PaddingExtend::Always),
    ] {
        let cfg = Config::parse(&format!("[window]\npadding_extend = \"{raw}\"\n")).unwrap();
        assert_eq!(cfg.window.padding_extend, expected);
    }
    assert!(Config::parse("[window]\npadding_extend = \"invalid\"\n").is_err());

    let parsed = Config::parse(
        "[window]\npadding_extend = \"always\"\nprogram_header_color = true\n\
         [colors]\nlinear_blending = true\n\
         [terminal]\nselection_corner_radius = 6.5\ncopy_pulse = false\n",
    )
    .unwrap();
    assert_eq!(parsed.window.padding_extend, PaddingExtend::Always);
    assert!(parsed.window.program_header_color);
    assert!(parsed.colors.linear_blending);
    assert_eq!(parsed.terminal.selection_corner_radius, 6.5);
    assert!(!parsed.terminal.copy_pulse);

    for bad in [
        "[terminal]\nselection_corner_radius = -0.1\n",
        "[terminal]\nselection_corner_radius = 33.0\n",
        "[terminal]\nselection_corner_radius = nan\n",
    ] {
        assert!(Config::parse(bad).is_err(), "{bad}");
    }

    let dir = std::env::temp_dir().join(format!("thurm-renderer-settings-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("config.toml");
    std::fs::write(&cfg_path, DEFAULT_CONFIG_TOML).unwrap();

    settings::set_at(&cfg_path, "window.padding_extend", &serde_json::json!("off")).unwrap();
    settings::set_at(
        &cfg_path,
        "window.program_header_color",
        &serde_json::json!(true),
    )
    .unwrap();
    settings::set_at(&cfg_path, "colors.linear_blending", &serde_json::json!(true)).unwrap();
    settings::set_at(
        &cfg_path,
        "terminal.selection_corner_radius",
        &serde_json::json!(5.25),
    )
    .unwrap();
    settings::set_at(&cfg_path, "terminal.copy_pulse", &serde_json::json!(false)).unwrap();

    let (reloaded, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(reloaded.window.padding_extend, PaddingExtend::Off);
    assert!(reloaded.window.program_header_color);
    assert!(reloaded.colors.linear_blending);
    assert_eq!(reloaded.terminal.selection_corner_radius, 5.25);
    assert!(!reloaded.terminal.copy_pulse);

    let view = settings::view_at(&cfg_path);
    let items = view["settings"].as_array().unwrap();
    for key in [
        "window.padding_extend",
        "window.program_header_color",
        "colors.linear_blending",
        "terminal.selection_corner_radius",
        "terminal.copy_pulse",
    ] {
        let item = items.iter().find(|s| s["key"] == key).unwrap();
        assert_eq!(item["source"], "overlay", "{key}");
        assert!(!item["doc"].as_str().unwrap().is_empty(), "{key}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn smooth_resize_and_cursor_shader_settings_parse_and_roundtrip() {
    let def = Config::default();
    assert!(def.terminal.smooth_resize);
    assert_eq!(def.cursor.shader, CursorShader::None);
    assert!(def.cursor.shader_custom_path.is_empty());

    let shipped = Config::parse_strict(DEFAULT_CONFIG_TOML).unwrap();
    assert_eq!(
        Config {
            config_version: 0,
            ..shipped
        },
        def
    );

    let example = Config::parse_strict(include_str!("../../../config.example.toml")).unwrap();
    assert_eq!(
        Config {
            config_version: 0,
            ..example
        },
        def
    );

    for (raw, expected) in [
        ("none", CursorShader::None),
        ("warp", CursorShader::Warp),
        ("sweep", CursorShader::Sweep),
        ("comet", CursorShader::Comet),
        ("blaze", CursorShader::Blaze),
        ("blaze_tapered", CursorShader::BlazeTapered),
        ("blaze_no_trail", CursorShader::BlazeNoTrail),
        ("rainbow", CursorShader::Rainbow),
        ("gradient", CursorShader::Gradient),
        ("frozen", CursorShader::Frozen),
    ] {
        let cfg = Config::parse(&format!("[cursor]\nshader = \"{raw}\"\n")).unwrap();
        assert_eq!(cfg.cursor.shader, expected);
    }
    assert!(Config::parse("[cursor]\nshader = \"invalid_shader\"\n").is_err());
    assert!(Config::parse("[cursor]\nshader_custom_path = \"bad\\u0000path\"\n").is_err());

    let parsed = Config::parse(
        "[terminal]\nsmooth_resize = false\n\
         [cursor]\nshader = \"blaze_tapered\"\nshader_custom_path = \"~/.config/thurm/cursor.glsl\"\n",
    )
    .unwrap();
    assert!(!parsed.terminal.smooth_resize);
    assert_eq!(parsed.cursor.shader, CursorShader::BlazeTapered);
    assert_eq!(
        parsed.cursor.shader_custom_path,
        "~/.config/thurm/cursor.glsl"
    );

    let dir = std::env::temp_dir().join(format!("thurm-cursor-shader-settings-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("config.toml");
    std::fs::write(&cfg_path, DEFAULT_CONFIG_TOML).unwrap();

    settings::set_at(&cfg_path, "terminal.smooth_resize", &serde_json::json!(false)).unwrap();
    settings::set_at(&cfg_path, "cursor.shader", &serde_json::json!("comet")).unwrap();
    settings::set_at(
        &cfg_path,
        "cursor.shader_custom_path",
        &serde_json::json!("/tmp/custom_cursor.glsl"),
    )
    .unwrap();
    assert!(settings::set_at(
        &cfg_path,
        "cursor.shader_custom_path",
        &serde_json::json!("bad\0path"),
    )
    .is_err());

    let (reloaded, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(!reloaded.terminal.smooth_resize);
    assert_eq!(reloaded.cursor.shader, CursorShader::Comet);
    assert_eq!(reloaded.cursor.shader_custom_path, "/tmp/custom_cursor.glsl");

    let view = settings::view_at(&cfg_path);
    let items = view["settings"].as_array().unwrap();
    for key in [
        "terminal.smooth_resize",
        "cursor.shader",
        "cursor.shader_custom_path",
    ] {
        let item = items.iter().find(|s| s["key"] == key).unwrap();
        assert_eq!(item["source"], "overlay", "{key}");
        assert!(!item["doc"].as_str().unwrap().is_empty(), "{key}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wireguard_profiles_parse_validate_and_redact_secrets() {
    let valid_priv = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
    let valid_pub = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";
    let valid_psk = "AwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwM=";

    let toml = format!(
        r#"
[wireguard.home]
endpoint = "vpn.example.com:51820"
server_public_key = "{valid_pub}"
private_key = "{valid_priv}"
preshared_key = "{valid_psk}"
client_ip = "10.0.10.2/24"
mtu = 1380
persistent_keepalive_secs = 25
allowed_ips = ["10.0.10.0/24"]

[[remote]]
name = "homelab"
host = "me@10.0.10.5"
wireguard = "home"
"#
    );
    let (cfg, warnings) = Config::parse_with_warnings(&toml).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let wg = cfg.wireguard("home").expect("wireguard profile");
    assert_eq!(wg.endpoint.as_deref(), Some("vpn.example.com:51820"));
    assert_eq!(wg.address.as_deref(), Some("10.0.10.2/24"));
    assert_eq!(wg.mtu, Some(1380));
    assert_eq!(wg.persistent_keepalive_secs, Some(25));
    assert_eq!(
        cfg.remote("homelab").and_then(|r| r.wireguard.as_deref()),
        Some("home")
    );

    // Secrets must NEVER appear in Debug, Display, or UI JSON serialization.
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains(valid_priv), "private_key leaked in Debug");
    assert!(!dbg.contains(valid_psk), "preshared_key leaked in Debug");
    assert!(dbg.contains("[REDACTED]"));

    let ui_json = cfg.ui_json(true);
    assert!(!ui_json.contains(valid_priv), "private_key leaked in ui_json");
    assert!(!ui_json.contains(valid_psk), "preshared_key leaked in ui_json");
    assert!(ui_json.contains("[REDACTED]"));

    // config_file profile without inline keys is valid.
    let cf = Config::parse(
        r#"
[wireguard.unifi]
config_file = "~/.config/thurm/unifi.conf"

[[remote]]
name = "box"
host = "me@10.0.10.5"
wireguard = "unifi"
"#,
    )
    .unwrap();
    assert_eq!(
        cf.wireguard("unifi").unwrap().config_file.as_deref(),
        Some("~/.config/thurm/unifi.conf")
    );

    // Reject unknown profile reference, all-zero keys, key+file ambiguity, bad endpoint/CIDR/MTU.
    for bad in [
        "[[remote]]\nname = \"x\"\nhost = \"me@10.0.10.5\"\nwireguard = \"missing\"\n",
        &format!(
            "[wireguard.bad]\nendpoint = \"1.2.3.4:51820\"\nserver_public_key = \"{valid_pub}\"\n\
             private_key = \"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\"\naddress = \"10.0.0.2/24\"\n"
        ),
        &format!(
            "[wireguard.bad]\nendpoint = \"1.2.3.4:51820\"\nserver_public_key = \"{valid_pub}\"\n\
             private_key = \"{valid_priv}\"\nprivate_key_file = \"/tmp/k\"\naddress = \"10.0.0.2/24\"\n"
        ),
        &format!(
            "[wireguard.bad]\nendpoint = \"1.2.3.4:51820\"\nserver_public_key = \"{valid_pub}\"\n\
             private_key_file = \"/tmp/k\"\naddress = \"10.0.0.2/24\"\nmtu = 0\n"
        ),
        &format!(
            "[wireguard.bad]\nendpoint = \"1.2.3.4:0\"\nserver_public_key = \"{valid_pub}\"\n\
             private_key_file = \"/tmp/k\"\naddress = \"10.0.0.2/24\"\n"
        ),
        &format!(
            "[wireguard.bad]\nendpoint = \"1.2.3.4:51820\"\nserver_public_key = \"{valid_pub}\"\n\
             private_key_file = \"/tmp/k\"\naddress = \"10.0.0.2/33\"\n"
        ),
        &format!(
            "[wireguard.bad]\nendpoint = \"1.2.3.4:51820\"\nserver_public_key = \"{valid_pub}\"\n\
             private_key_file = \"/tmp/k\"\naddress = \"10.0.0.2/24\"\nallowed_ips = []\n"
        ),
        &format!(
            "[wireguard.home]\nendpoint = \"1.2.3.4:51820\"\nserver_public_key = \"{valid_pub}\"\n\
             private_key = \"{valid_priv}\"\naddress = \"10.0.0.2/24\"\n\
             [[remote]]\nname = \"box\"\nhost = \"me@10.0.0.5\"\ntailnet = \"wss://box.ts.net/v1/connect\"\nwireguard = \"home\"\n"
        ),
        &format!(
            "[wireguard.home]\nendpoint = \"1.2.3.4:51820\"\nserver_public_key = \"{valid_pub}\"\n\
             private_key = \"{valid_priv}\"\naddress = \"10.0.0.2/24\"\n\
             [[remote]]\nname = \"box\"\nhost = \"me@10.0.0.5\"\nwireguard = \" home \"\n"
        ),
    ] {
        assert!(Config::parse(bad).is_err(), "expected error for:\n{bad}");
    }

    // Round-trip via with_remote_added and with_remote_setting.
    let base = format!(
        "[wireguard.home]\nendpoint = \"1.2.3.4:51820\"\nserver_public_key = \"{valid_pub}\"\n\
         private_key_file = \"/tmp/wg.key\"\naddress = \"10.0.10.2/24\"\n"
    );
    let r = RemoteConfig {
        name: "homelab".into(),
        host: "me@10.0.10.5".into(),
        socket: None,
        enabled: true,
        clipboard_read: ClipboardRead::Ask,
        tailnet: None,
        daemon_id: Some("id-1".into()),
        forward_links: true,
        icon: None,
        wireguard: Some("home".into()),
    };
    let added = with_remote_added(&base, &r).unwrap();
    assert!(added.contains("wireguard = \"home\""), "{added}");
    assert_eq!(Config::parse(&added).unwrap().remote, vec![r]);
    let cleared = with_remote_setting(&added, "homelab", "wireguard", "\"\"").unwrap();
    let parsed = Config::parse(&cleared).unwrap();
    assert_eq!(parsed.remote[0].wireguard, None);
    assert_eq!(parsed.remote[0].daemon_id, None);
}

#[test]
fn settings_view_at_redacts_wireguard_secrets_for_valid_and_invalid_configs() {
    let valid_pub = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";
    let secret_priv = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
    let secret_psk = "AwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwM=";

    let dir = std::env::temp_dir().join(format!("thurm-settings-wg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("config.toml");

    // 1. Valid config: both value and file_value must redact private_key and preshared_key.
    std::fs::write(
        &cfg_path,
        format!(
            "[wireguard.home]\n\
             endpoint = \"203.0.113.10:51820\"\n\
             server_public_key = \"{valid_pub}\"\n\
             private_key = \"{secret_priv}\"\n\
             preshared_key = \"{secret_psk}\"\n\
             address = \"10.0.10.2/24\"\n"
        ),
    )
    .unwrap();
    let view_valid = crate::settings::view_at(&cfg_path).to_string();
    assert!(!view_valid.contains(secret_priv), "leaked private_key: {view_valid}");
    assert!(!view_valid.contains(secret_psk), "leaked preshared_key: {view_valid}");
    assert!(view_valid.contains("[REDACTED]"));

    // 2. Invalid config (e.g. out-of-range mtu) hitting error fallback must STILL redact file_value.
    std::fs::write(
        &cfg_path,
        format!(
            "[wireguard.home]\n\
             endpoint = \"203.0.113.10:51820\"\n\
             server_public_key = \"{valid_pub}\"\n\
             private_key = \"{secret_priv}\"\n\
             preshared_key = \"{secret_psk}\"\n\
             address = \"10.0.10.2/24\"\n\
             mtu = 0\n"
        ),
    )
    .unwrap();
    let view_invalid = crate::settings::view_at(&cfg_path);
    assert!(view_invalid["error"].is_string());
    let serialized = view_invalid.to_string();
    assert!(!serialized.contains(secret_priv), "leaked private_key on error fallback: {serialized}");
    assert!(!serialized.contains(secret_psk), "leaked preshared_key on error fallback: {serialized}");
    let wg_entry = view_invalid["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["key"] == "wireguard")
        .unwrap();
    assert_eq!(wg_entry["file_value"]["home"]["private_key"], "[REDACTED]");
    assert_eq!(wg_entry["file_value"]["home"]["preshared_key"], "[REDACTED]");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ssh_agent_settings_parse_validate_and_overlay_roundtrip() {
    let def = Config::default();
    assert_eq!(def.ssh_agent, SshAgent::System);
    assert!(def.ssh_agent_socket.is_empty());

    for (raw, expected) in [
        ("system", SshAgent::System),
        ("1password", SshAgent::OnePassword),
        ("secretive", SshAgent::Secretive),
        ("bitwarden", SshAgent::Bitwarden),
        ("yubikey_agent", SshAgent::YubikeyAgent),
        ("gpg_agent", SshAgent::GpgAgent),
        ("custom", SshAgent::Custom),
    ] {
        let cfg = Config::parse(&format!("ssh_agent = \"{raw}\"\n")).unwrap();
        assert_eq!(cfg.ssh_agent, expected);
    }

    assert!(Config::parse("ssh_agent = \"unknown\"\n").is_err());
    assert!(Config::parse("ssh_agent_socket = \"relative.sock\"\n").is_err());
    assert!(Config::parse("ssh_agent_socket = \"/tmp/bad\\\"quote.sock\"\n").is_err());
    assert!(Config::parse("ssh_agent_socket = \"/tmp/bad\\u2028line.sock\"\n").is_err());
    assert!(Config::parse("ssh_agent = \"custom\"\nssh_agent_socket = \"~/my/agent.sock\"\n").is_ok());

    // Overlay write when [font] already exists in settings.toml must keep top-level keys valid TOML.
    let dir = std::env::temp_dir().join(format!("thurm-ssh-overlay-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("config.toml");
    std::fs::write(&cfg_path, "").unwrap();
    settings::set_at(&cfg_path, "font.size", &serde_json::json!(15.0)).unwrap();
    settings::set_at(&cfg_path, "ssh_agent", &serde_json::json!("custom")).unwrap();
    settings::set_at(
        &cfg_path,
        "ssh_agent_socket",
        &serde_json::json!("~/custom/agent.sock"),
    )
    .unwrap();
    assert!(
        settings::set_at(&cfg_path, "ssh_agent_socket", &serde_json::json!("relative.sock")).is_err()
    );

    let (loaded, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(loaded.font.size, 15.0);
    assert_eq!(loaded.ssh_agent, SshAgent::Custom);
    assert_eq!(loaded.ssh_agent_socket, "~/custom/agent.sock");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn idle_suspend_secs_defaults_validates_and_roundtrips() {
    let def = Config::default();
    assert_eq!(def.session.idle_suspend_secs, 1800);

    let shipped = Config::parse_strict(DEFAULT_CONFIG_TOML).unwrap();
    assert_eq!(shipped.session.idle_suspend_secs, 1800);

    let example = Config::parse_strict(include_str!("../../../config.example.toml")).unwrap();
    assert_eq!(example.session.idle_suspend_secs, 1800);

    let disabled = Config::parse("[session]\nidle_suspend_secs = 0\n").unwrap();
    assert_eq!(disabled.session.idle_suspend_secs, 0);

    let max_valid = Config::parse("[session]\nidle_suspend_secs = 86400\n").unwrap();
    assert_eq!(max_valid.session.idle_suspend_secs, 86400);

    assert!(Config::parse("[session]\nidle_suspend_secs = 86401\n").is_err());

    let dir = std::env::temp_dir().join(format!("thurm-idle-suspend-cfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("config.toml");
    std::fs::write(&cfg_path, DEFAULT_CONFIG_TOML).unwrap();

    settings::set_at(&cfg_path, "session.idle_suspend_secs", &serde_json::json!(900)).unwrap();
    assert!(settings::set_at(&cfg_path, "session.idle_suspend_secs", &serde_json::json!(86401)).is_err());
    assert!(settings::set_at(&cfg_path, "session.idle_suspend_secs", &serde_json::json!(-1)).is_err());

    let (reloaded, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(reloaded.session.idle_suspend_secs, 900);

    let view = settings::view_at(&cfg_path);
    let item = view["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["key"] == "session.idle_suspend_secs")
        .unwrap();
    assert_eq!(item["source"], "overlay");
    assert_eq!(item["value"], 900);
    assert!(!item["doc"].as_str().unwrap().is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn platform_ux_settings_defaults_parse_and_validate() {
    let defaults = Config::default();
    assert_eq!(
        defaults.window.app_icon_visibility,
        AppIconVisibility::DockOnly
    );
    assert_eq!(
        defaults.terminal.custom_url_schemes,
        CustomUrlSchemesMode::Ask
    );
    assert!(defaults.terminal.trusted_url_schemes.is_empty());
    assert!(!defaults.updates.quiet_update_relaunch);

    let parsed = Config::parse(
        r#"
[window]
app_icon_visibility = "menu_bar_only"

[terminal]
custom_url_schemes = "always"
trusted_url_schemes = ["VSCode", "obsidian", "vscode", "Itms-Apps+1.0-foo"]

[updates]
quiet_update_relaunch = true
"#,
    )
    .unwrap();
    assert_eq!(
        parsed.window.app_icon_visibility,
        AppIconVisibility::MenuBarOnly
    );
    assert_eq!(
        parsed.terminal.custom_url_schemes,
        CustomUrlSchemesMode::Always
    );
    assert_eq!(
        parsed.terminal.trusted_url_schemes,
        vec!["vscode", "obsidian", "itms-apps+1.0-foo"]
    );
    assert!(parsed.updates.quiet_update_relaunch);

    let vis = Config::parse("[window]\napp_icon_visibility = \"dock_and_menu_bar\"\n").unwrap();
    assert_eq!(
        vis.window.app_icon_visibility,
        AppIconVisibility::DockAndMenuBar
    );

    // Invalid enum values are rejected.
    assert!(Config::parse("[window]\napp_icon_visibility = \"hidden\"\n").is_err());
    assert!(Config::parse("[terminal]\ncustom_url_schemes = \"allow\"\n").is_err());

    // Blocked dangerous schemes, prompt-only schemes, http/https, and invalid RFC 3986 schemes are rejected.
    for bad in [
        "javascript",
        "JavaScript",
        "data",
        "vbscript",
        "blob",
        "about",
        "file",
        "applescript",
        "osascript",
        "shortcuts",
        "x-man-page",
        "scripteditor",
        "x-apple.scripteditor",
        "smb",
        "afp",
        "nfs",
        "cifs",
        "ssh",
        "telnet",
        "vnc",
        "rdp",
        "http",
        "https",
        "",
        "123bad",
        "bad_scheme",
        "vscode://",
        "bad scheme",
    ] {
        let toml = format!("[terminal]\ntrusted_url_schemes = [\"{bad}\"]\n");
        assert!(Config::parse(&toml).is_err(), "expected error for {bad:?}");
    }

    // Roundtrip through settings overlay.
    let dir = std::env::temp_dir().join(format!("thurm-platform-ux-cfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("config.toml");
    std::fs::write(&cfg_path, "").unwrap();

    settings::set_at(
        &cfg_path,
        "window.app_icon_visibility",
        &serde_json::json!("dock_and_menu_bar"),
    )
    .unwrap();
    settings::set_at(
        &cfg_path,
        "terminal.custom_url_schemes",
        &serde_json::json!("never"),
    )
    .unwrap();
    settings::set_at(
        &cfg_path,
        "terminal.trusted_url_schemes",
        &serde_json::json!(["Obsidian", "vscode", "obsidian"]),
    )
    .unwrap();
    settings::set_at(
        &cfg_path,
        "updates.quiet_update_relaunch",
        &serde_json::json!(true),
    )
    .unwrap();
    assert!(
        settings::set_at(
            &cfg_path,
            "terminal.trusted_url_schemes",
            &serde_json::json!(["javascript"]),
        )
        .is_err()
    );

    let (loaded, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(
        loaded.window.app_icon_visibility,
        AppIconVisibility::DockAndMenuBar
    );
    assert_eq!(
        loaded.terminal.custom_url_schemes,
        CustomUrlSchemesMode::Never
    );
    assert_eq!(
        loaded.terminal.trusted_url_schemes,
        vec!["obsidian", "vscode"]
    );
    assert!(loaded.updates.quiet_update_relaunch);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn settings_ux_and_ergonomics_defaults_parse_and_roundtrip() {
    let def = Config::default();
    assert_eq!(def.window.option_as_alt, OptionAsAlt::None);
    assert_eq!(def.window.pane_headers, PaneHeadersMode::Always);
    assert_eq!(def.window.toolbar_visibility, ToolbarVisibility::Always);
    assert!(!def.window.focus_follows_mouse);
    assert!(def.window.pinch_to_zoom);
    assert_eq!(def.terminal.terminal_anchor, TerminalAnchor::Top);

    let shipped = Config::parse_strict(DEFAULT_CONFIG_TOML).unwrap();
    assert_eq!(
        Config {
            config_version: 0,
            ..shipped
        },
        def
    );

    let example = Config::parse_strict(include_str!("../../../config.example.toml")).unwrap();
    assert_eq!(
        Config {
            config_version: 0,
            ..example
        },
        def
    );

    // Backward-compatible boolean pane_headers.
    assert_eq!(
        Config::parse("[window]\npane_headers = true\n")
            .unwrap()
            .window
            .pane_headers,
        PaneHeadersMode::Always
    );
    assert_eq!(
        Config::parse("[window]\npane_headers = false\n")
            .unwrap()
            .window
            .pane_headers,
        PaneHeadersMode::Hidden
    );
    assert_eq!(
        Config::parse("[window]\npane_headers = \"hover\"\n")
            .unwrap()
            .window
            .pane_headers,
        PaneHeadersMode::Hover
    );
    assert!(Config::parse("[window]\npane_headers = \"never\"\n").is_err());

    assert_eq!(
        Config::parse("[window]\noption_as_alt = \"automatic\"\n")
            .unwrap()
            .window
            .option_as_alt,
        OptionAsAlt::Automatic
    );
    assert_eq!(
        Config::parse("[window]\ntoolbar_visibility = \"hover\"\n")
            .unwrap()
            .window
            .toolbar_visibility,
        ToolbarVisibility::Hover
    );
    assert_eq!(
        Config::parse("[window]\ntoolbar_visibility = \"hidden\"\n")
            .unwrap()
            .window
            .toolbar_visibility,
        ToolbarVisibility::Hidden
    );
    assert!(Config::parse("[window]\ntoolbar_visibility = \"never\"\n").is_err());

    assert_eq!(
        Config::parse("[terminal]\nterminal_anchor = \"bottom\"\n")
            .unwrap()
            .terminal
            .terminal_anchor,
        TerminalAnchor::Bottom
    );
    assert!(Config::parse("[terminal]\nterminal_anchor = \"center\"\n").is_err());

    // Roundtrip via settings::set_at + view_at + value_of.
    let dir = std::env::temp_dir().join(format!("thurm-settings-ux-cfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("config.toml");
    std::fs::write(&cfg_path, DEFAULT_CONFIG_TOML).unwrap();

    settings::set_at(
        &cfg_path,
        "window.option_as_alt",
        &serde_json::json!("automatic"),
    )
    .unwrap();
    settings::set_at(&cfg_path, "window.pane_headers", &serde_json::json!("hover")).unwrap();
    settings::set_at(
        &cfg_path,
        "window.toolbar_visibility",
        &serde_json::json!("hidden"),
    )
    .unwrap();
    settings::set_at(
        &cfg_path,
        "window.focus_follows_mouse",
        &serde_json::json!(true),
    )
    .unwrap();
    settings::set_at(&cfg_path, "window.pinch_to_zoom", &serde_json::json!(false)).unwrap();
    settings::set_at(
        &cfg_path,
        "terminal.terminal_anchor",
        &serde_json::json!("bottom"),
    )
    .unwrap();

    let (reloaded, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(reloaded.window.option_as_alt, OptionAsAlt::Automatic);
    assert_eq!(reloaded.window.pane_headers, PaneHeadersMode::Hover);
    assert_eq!(
        reloaded.window.toolbar_visibility,
        ToolbarVisibility::Hidden
    );
    assert!(reloaded.window.focus_follows_mouse);
    assert!(!reloaded.window.pinch_to_zoom);
    assert_eq!(reloaded.terminal.terminal_anchor, TerminalAnchor::Bottom);

    assert_eq!(
        settings::value_of(&reloaded, "window.pane_headers").unwrap(),
        serde_json::json!("hover")
    );
    assert_eq!(
        settings::value_of(&reloaded, "terminal.terminal_anchor").unwrap(),
        serde_json::json!("bottom")
    );
    assert!(settings::value_of(&reloaded, "window.nope").is_err());

    // Legacy boolean set via settings::set_at maps cleanly.
    settings::set_at(&cfg_path, "window.pane_headers", &serde_json::json!(false)).unwrap();
    let (legacy_off, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(legacy_off.window.pane_headers, PaneHeadersMode::Hidden);

    let view = settings::view_at(&cfg_path);
    let items = view["settings"].as_array().unwrap();
    for key in [
        "window.option_as_alt",
        "window.pane_headers",
        "window.toolbar_visibility",
        "window.focus_follows_mouse",
        "window.pinch_to_zoom",
        "terminal.terminal_anchor",
    ] {
        let item = items.iter().find(|s| s["key"] == key).unwrap();
        assert_eq!(item["source"], "overlay", "{key}");
        assert!(!item["doc"].as_str().unwrap().is_empty(), "{key}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
