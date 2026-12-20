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
    assert_eq!(def.cursor.shader_min_distance, 2);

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

    for distance in [0u32, 1, 5, 1000] {
        let cfg = Config::parse(&format!("[cursor]\nshader_min_distance = {distance}\n")).unwrap();
        assert_eq!(cfg.cursor.shader_min_distance, distance);
    }
    for bad in [
        "[cursor]\nshader_min_distance = -1\n",
        "[cursor]\nshader_min_distance = 1001\n",
    ] {
        assert!(Config::parse(bad).is_err(), "{bad}");
    }

    let parsed = Config::parse(
        "[terminal]\nsmooth_resize = false\n\
         [cursor]\nshader = \"blaze_tapered\"\nshader_custom_path = \"~/.config/thurm/cursor.glsl\"\nshader_min_distance = 4\n",
    )
    .unwrap();
    assert!(!parsed.terminal.smooth_resize);
    assert_eq!(parsed.cursor.shader, CursorShader::BlazeTapered);
    assert_eq!(
        parsed.cursor.shader_custom_path,
        "~/.config/thurm/cursor.glsl"
    );
    assert_eq!(parsed.cursor.shader_min_distance, 4);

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
    settings::set_at(&cfg_path, "cursor.shader_min_distance", &serde_json::json!(5)).unwrap();
    assert!(settings::set_at(
        &cfg_path,
        "cursor.shader_custom_path",
        &serde_json::json!("bad\0path"),
    )
    .is_err());
    assert!(settings::set_at(
        &cfg_path,
        "cursor.shader_min_distance",
        &serde_json::json!(-1),
    )
    .is_err());
    assert!(settings::set_at(
        &cfg_path,
        "cursor.shader_min_distance",
        &serde_json::json!(1001),
    )
    .is_err());

    let (reloaded, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(!reloaded.terminal.smooth_resize);
    assert_eq!(reloaded.cursor.shader, CursorShader::Comet);
    assert_eq!(reloaded.cursor.shader_custom_path, "/tmp/custom_cursor.glsl");
    assert_eq!(reloaded.cursor.shader_min_distance, 5);

    let view = settings::view_at(&cfg_path);
    let items = view["settings"].as_array().unwrap();
    for key in [
        "terminal.smooth_resize",
        "cursor.shader",
        "cursor.shader_custom_path",
        "cursor.shader_min_distance",
    ] {
        let item = items.iter().find(|s| s["key"] == key).unwrap();
        assert_eq!(item["source"], "overlay", "{key}");
        assert!(!item["doc"].as_str().unwrap().is_empty(), "{key}");
    }
    let min_dist = items
        .iter()
        .find(|s| s["key"] == "cursor.shader_min_distance")
        .unwrap();
    assert_eq!(min_dist["kind"], "int");
    assert_eq!(min_dist["default"], 2);
    assert_eq!(min_dist["value"], 5);
    assert_eq!(min_dist["min"], 0.0);
    assert_eq!(min_dist["max"], 1000.0);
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
        daemon_id: Some("id-1".into()),
        wireguard: Some("home".into()),
        ..Default::default()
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

#[test]
fn parse_wg_quick_conf_validates_and_clamps() {
    let priv_b64 = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
    let pub_b64 = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";
    let psk_b64 = "AwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwM=";

    let conf = format!(
        "\u{feff}# UniFi export\n\
         [Interface]\n\
         PrivateKey = {priv_b64} ; inline comment\n\
         Address = 10.66.66.2/24\n\
         Address = fd00:66::2/64\n\
         DNS = 1.1.1.1, 2606:4700:4700::1111\n\
         ListenPort = 51820\n\
         MTU = 9000\n\
         \n\
         [Peer]\n\
         PublicKey = {pub_b64}\n\
         PresharedKey = {psk_b64}\n\
         Endpoint = [2001:db8::1]:51820\n\
         AllowedIPs = 10.66.66.0/24\n\
         AllowedIPs = fd00:66::/64\n\
         PersistentKeepalive = 25\n"
    );
    let parsed = parse_wg_quick_conf(&conf).unwrap();
    assert_eq!(parsed.endpoint.as_deref(), Some("[2001:db8::1]:51820"));
    assert_eq!(parsed.server_public_key.as_deref(), Some(pub_b64));
    assert_eq!(parsed.private_key.as_ref().map(RedactedSecret::expose), Some(priv_b64));
    assert_eq!(parsed.preshared_key.as_ref().map(RedactedSecret::expose), Some(psk_b64));
    assert_eq!(parsed.address.as_deref(), Some("10.66.66.2/24, fd00:66::2/64"));
    assert_eq!(parsed.mtu, Some(WG_MAX_MTU));
    assert_eq!(parsed.persistent_keepalive_secs, Some(25));
    assert_eq!(
        parsed.allowed_ips.as_deref(),
        Some(&["10.66.66.0/24".to_owned(), "fd00:66::/64".to_owned()][..])
    );

    // PersistentKeepalive = off preserves explicit 0; low MTU clamps to WG_MIN_MTU.
    let off_conf = format!(
        "[Interface]\nPrivateKey = {priv_b64}\nAddress = 10.0.0.2/24\nMTU = 500\n\
         [Peer]\nPublicKey = {pub_b64}\nEndpoint = vpn.example.com:51820\n\
         AllowedIPs = 0.0.0.0/0\nPersistentKeepalive = off\n"
    );
    let off = parse_wg_quick_conf(&off_conf).unwrap();
    assert_eq!(off.mtu, Some(WG_MIN_MTU));
    assert_eq!(off.persistent_keepalive_secs, Some(0));

    // Reject oversized, NUL bytes, bad keys (without echoing secrets), bad MTU, missing sections.
    let huge = "a".repeat(WG_MAX_CONF_BYTES + 1);
    assert!(parse_wg_quick_conf(&huge).is_err());
    let bad_priv_secret = "not-a-valid-secret-key-value-do-not-leak";
    let err = parse_wg_quick_conf(&format!(
        "[Interface]\nPrivateKey = {bad_priv_secret}\nAddress = 10.0.0.2/24\n\
         [Peer]\nPublicKey = {pub_b64}\nEndpoint = 1.2.3.4:51820\nAllowedIPs = 0.0.0.0/0\n"
    ))
    .unwrap_err();
    assert!(!err.contains(bad_priv_secret), "secret leaked in error: {err}");
    assert!(parse_wg_quick_conf("[Interface]\nPrivateKey = AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=\n").is_err());
    assert!(parse_wg_quick_conf(&format!(
        "[Interface]\nPrivateKey = {priv_b64}\nAddress = 10.0.0.2/24\nMTU = 0\n\
         [Peer]\nPublicKey = {pub_b64}\nEndpoint = 1.2.3.4:51820\nAllowedIPs = 0.0.0.0/0\n"
    ))
    .is_err());
}

#[test]
fn upsert_and_remove_wireguard_profile_enforce_0600_secrets_and_guards() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let priv_b64 = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
    let pub_b64 = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";
    let psk_b64 = "AwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwM=";

    let dir = std::env::temp_dir().join(format!("thurm-wg-upsert-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("config.toml");
    let overlay_path = overlay::path_beside(&cfg_path);
    std::fs::write(&cfg_path, "[font]\nsize = 14.0\n").unwrap();

    // Pre-create settings.toml with loose 0o644 permissions to verify atomic 0o600 upgrade.
    std::fs::write(&overlay_path, "[font]\nsize = 15.0\n").unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&overlay_path, std::fs::Permissions::from_mode(0o644)).unwrap();

    let initial = WireGuardConfig {
        endpoint: Some("203.0.113.10:51820".into()),
        server_public_key: Some(pub_b64.into()),
        private_key: Some(RedactedSecret::from(priv_b64)),
        private_key_file: None,
        preshared_key: Some(RedactedSecret::from(psk_b64)),
        preshared_key_file: None,
        address: Some("10.0.10.2/24".into()),
        mtu: Some(1380),
        persistent_keepalive_secs: Some(25),
        allowed_ips: Some(vec!["10.0.10.0/24".into()]),
        config_file: None,
    };
    upsert_wireguard_profile(&cfg_path, "home", &initial, false).unwrap();

    #[cfg(unix)]
    {
        let mode = std::fs::metadata(&overlay_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "settings.toml with inline WG secrets must be 0o600");
    }

    // Subsequent normal setting write keeps 0o600.
    settings::set_at(&cfg_path, "font.size", &serde_json::json!(16.0)).unwrap();
    #[cfg(unix)]
    {
        let mode = std::fs::metadata(&overlay_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Edit endpoint + MTU with preserve_existing_secrets=true and omitted/redacted secrets.
    let edited = WireGuardConfig {
        endpoint: Some("203.0.113.20:51820".into()),
        server_public_key: Some(pub_b64.into()),
        private_key: None,
        private_key_file: None,
        preshared_key: Some(RedactedSecret::from(WG_REDACTED_SENTINEL)),
        preshared_key_file: None,
        address: Some("10.0.10.2/24".into()),
        mtu: Some(1400),
        persistent_keepalive_secs: Some(30),
        allowed_ips: Some(vec!["10.0.10.0/24".into()]),
        config_file: None,
    };
    upsert_wireguard_profile(&cfg_path, "home", &edited, true).unwrap();
    let (loaded, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let wg = loaded.wireguard("home").unwrap();
    assert_eq!(wg.endpoint.as_deref(), Some("203.0.113.20:51820"));
    assert_eq!(wg.mtu, Some(1400));
    assert_eq!(wg.persistent_keepalive_secs, Some(30));
    assert_eq!(wg.private_key.as_ref().map(RedactedSecret::expose), Some(priv_b64));
    assert_eq!(wg.preshared_key.as_ref().map(RedactedSecret::expose), Some(psk_b64));

    // Verify settings::view_at exposes non-secret summary metadata without leaking secrets.
    let view = settings::view_at(&cfg_path);
    let view_text = view.to_string();
    assert!(!view_text.contains(priv_b64), "private_key leaked");
    assert!(!view_text.contains(psk_b64), "preshared_key leaked");
    let wg_item = view["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["key"] == "wireguard")
        .unwrap();
    let profiles = wg_item["profiles"].as_array().unwrap();
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0]["name"], "home");
    assert_eq!(profiles[0]["source"], "overlay");
    assert_eq!(profiles[0]["in_file"], false);
    assert_eq!(profiles[0]["in_overlay"], true);
    assert_eq!(profiles[0]["endpoint"], "203.0.113.20:51820");
    assert_eq!(profiles[0]["has_private_key"], true);
    assert_eq!(profiles[0]["has_preshared_key"], true);
    assert!(profiles[0].get("private_key").is_none());
    assert!(profiles[0].get("preshared_key").is_none());

    // Explicitly clearing preshared_key via empty string removes only PSK.
    let cleared_psk = WireGuardConfig {
        preshared_key: Some(RedactedSecret::from("")),
        ..edited.clone()
    };
    upsert_wireguard_profile(&cfg_path, "home", &cleared_psk, true).unwrap();
    let (loaded, _) = Config::load_with_warnings_from(&cfg_path).unwrap();
    let wg = loaded.wireguard("home").unwrap();
    assert_eq!(wg.private_key.as_ref().map(RedactedSecret::expose), Some(priv_b64));
    assert!(wg.preshared_key.is_none());

    // Add a remote host referencing `home`, verify remove refuses fail-closed!
    let host = RemoteConfig {
        name: "homelab".into(),
        host: "me@10.0.10.5".into(),
        wireguard: Some("home".into()),
        ..Default::default()
    };
    overlay::edit_remotes(&cfg_path, |t| with_remote_added(t, &host)).unwrap();
    let err = remove_wireguard_profile(&cfg_path, "home").unwrap_err();
    assert!(err.contains("homelab"), "expected host name in error: {err}");

    // Unassign wireguard from homelab, then removal succeeds.
    overlay::edit_remotes(&cfg_path, |t| {
        with_remote_setting(t, "homelab", "wireguard", "\"\"")
    })
    .unwrap();
    remove_wireguard_profile(&cfg_path, "home").unwrap();
    let (loaded, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(loaded.wireguard.is_empty());

    // Read-only base config.toml profile cannot be removed, and overlay override replaces whole.
    let ro_dir = dir.join("ro");
    std::fs::create_dir_all(&ro_dir).unwrap();
    let ro_cfg = ro_dir.join("config.toml");
    std::fs::write(
        &ro_cfg,
        format!(
            "[wireguard.basevpn]\n\
             endpoint = \"198.51.100.1:51820\"\n\
             server_public_key = \"{pub_b64}\"\n\
             private_key_file = \"/tmp/basevpn.key\"\n\
             address = \"10.20.0.2/24\"\n"
        ),
    )
    .unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&ro_cfg, std::fs::Permissions::from_mode(0o444)).unwrap();

    let ro_err = remove_wireguard_profile(&ro_cfg, "basevpn").unwrap_err();
    assert!(ro_err.contains("read-only"), "{ro_err}");

    // Switching basevpn (which had private_key_file in base) to inline private_key in overlay works
    // cleanly without private_key + private_key_file collision.
    let override_inline = WireGuardConfig {
        endpoint: Some("198.51.100.2:51820".into()),
        server_public_key: Some(pub_b64.into()),
        private_key: Some(RedactedSecret::from(priv_b64)),
        private_key_file: None,
        preshared_key: None,
        preshared_key_file: None,
        address: Some("10.20.0.2/24".into()),
        mtu: None,
        persistent_keepalive_secs: None,
        allowed_ips: None,
        config_file: None,
    };
    upsert_wireguard_profile(&ro_cfg, "basevpn", &override_inline, false).unwrap();
    let (ro_loaded, ro_warnings) = Config::load_with_warnings_from(&ro_cfg).unwrap();
    assert!(ro_warnings.is_empty(), "{ro_warnings:?}");
    let over = ro_loaded.wireguard("basevpn").unwrap();
    assert_eq!(over.endpoint.as_deref(), Some("198.51.100.2:51820"));
    assert!(over.private_key.is_some());
    assert!(over.private_key_file.is_none());

    #[cfg(unix)]
    std::fs::set_permissions(&ro_cfg, std::fs::Permissions::from_mode(0o644)).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn agents_default_view_defaults_validates_and_roundtrips() {
    assert_eq!(
        Config::default().agents.default_view,
        AgentDefaultView::Terminal
    );

    let shipped = Config::parse_strict(DEFAULT_CONFIG_TOML).unwrap();
    assert_eq!(shipped.agents.default_view, AgentDefaultView::Terminal);

    let chat_cfg = Config::parse("[agents]\ndefault_view = \"chat\"\n").unwrap();
    assert_eq!(chat_cfg.agents.default_view, AgentDefaultView::Chat);
    assert!(chat_cfg.ui_json(true).contains("\"default_view\":\"chat\""));
    assert!(Config::parse("[agents]\ndefault_view = \"split\"\n").is_err());

    let dir = std::env::temp_dir().join(format!("thurm-agents-default-view-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("config.toml");
    std::fs::write(&cfg_path, DEFAULT_CONFIG_TOML).unwrap();

    settings::set_at(&cfg_path, "agents.default_view", &serde_json::json!("chat")).unwrap();
    assert!(
        settings::set_at(&cfg_path, "agents.default_view", &serde_json::json!("invalid")).is_err()
    );

    let (reloaded, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(reloaded.agents.default_view, AgentDefaultView::Chat);

    let view = settings::view_at(&cfg_path);
    let item = view["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["key"] == "agents.default_view")
        .unwrap();
    assert_eq!(item["source"], "overlay");
    assert_eq!(item["value"], "chat");
    assert_eq!(item["default"], "terminal");
    assert!(!item["doc"].as_str().unwrap().is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

fn sample_rule(name: &str, action: PolicyAction, tool: &str) -> AgentPolicyRule {
    AgentPolicyRule {
        name: name.to_owned(),
        action,
        agents: Vec::new(),
        tools: vec![tool.to_owned()],
        command_glob: None,
        command_regex: None,
        path_glob: None,
        workspace: None,
        repo: None,
        within_repo: None,
        allow_outside_repo: false,
        allow_shell_operators: false,
        allow_destructive: false,
    }
}

#[test]
fn agent_policy_defaults_validation_and_bounds() {
    let def = AgentPolicyConfig::default();
    assert_eq!(def.default, PolicyDefault::Ask);
    assert!(def.audit_enabled);
    assert_eq!(def.audit_max_entries, DEFAULT_POLICY_AUDIT_ENTRIES);
    assert!(def.rules.is_empty());
    assert!(def.validate().is_ok());
    assert_eq!(Config::default().agents.policy, def);

    // Reject global `default = "allow"`.
    assert!(Config::parse("[agents.policy]\ndefault = \"allow\"\n").is_err());

    // Reject unknown fields (`deny_unknown_fields`).
    assert!(Config::parse("[agents.policy]\nbogus = true\n").is_err());
    assert!(
        Config::parse(
            "[[agents.policy.rules]]\nactions = \"allow\"\ntools = [\"Read\"]\n"
        )
        .is_err()
    );

    // `audit_max_entries` bounds: 10..=10_000.
    assert!(Config::parse("[agents.policy]\naudit_max_entries = 0\n").is_err());
    assert!(Config::parse("[agents.policy]\naudit_max_entries = 9\n").is_err());
    assert!(Config::parse("[agents.policy]\naudit_max_entries = 10001\n").is_err());
    assert!(Config::parse("[agents.policy]\naudit_max_entries = 10\n").is_ok());
    assert!(Config::parse("[agents.policy]\naudit_max_entries = 10000\n").is_ok());

    // Rule count cap: <= 256.
    let mut cfg_max = AgentPolicyConfig::default();
    for i in 0..MAX_POLICY_RULES {
        cfg_max
            .rules
            .push(sample_rule(&format!("r-{i}"), PolicyAction::Allow, "Read"));
    }
    assert!(cfg_max.validate().is_ok());
    cfg_max
        .rules
        .push(sample_rule("r-overflow", PolicyAction::Allow, "Read"));
    assert!(cfg_max.validate().is_err());

    // Selectorless rule forbidden.
    let selectorless = AgentPolicyConfig {
        rules: vec![AgentPolicyRule {
            name: "catch-all".into(),
            action: PolicyAction::Allow,
            agents: vec![],
            tools: vec![],
            command_glob: None,
            command_regex: None,
            path_glob: None,
            workspace: None,
            repo: None,
            within_repo: None,
            allow_outside_repo: false,
            allow_shell_operators: false,
            allow_destructive: false,
        }],
        ..Default::default()
    };
    assert!(selectorless.validate().is_err());

    // Contradictory `within_repo = true` + `allow_outside_repo = true` rejected.
    let mut contradictory = sample_rule("bad", PolicyAction::Allow, "Write");
    contradictory.within_repo = Some(true);
    contradictory.allow_outside_repo = true;
    assert!(
        AgentPolicyConfig {
            rules: vec![contradictory],
            ..Default::default()
        }
        .validate()
        .is_err()
    );

    // Length caps and control character checks.
    let mut long_name = sample_rule("ok", PolicyAction::Allow, "Read");
    long_name.name = "x".repeat(MAX_POLICY_NAME_LEN + 1);
    assert!(long_name.validate(0).is_err());

    let mut ctrl_name = sample_rule("bad\nname", PolicyAction::Allow, "Read");
    assert!(ctrl_name.validate(0).is_err());
    ctrl_name.name = "bad\0name".into();
    assert!(ctrl_name.validate(0).is_err());

    let mut long_tool = sample_rule("ok", PolicyAction::Allow, "Read");
    long_tool.tools = vec!["x".repeat(MAX_POLICY_NAME_LEN + 1)];
    assert!(long_tool.validate(0).is_err());

    let mut ctrl_agent = sample_rule("ok", PolicyAction::Allow, "Read");
    ctrl_agent.agents = vec!["claude\ncode".into()];
    assert!(ctrl_agent.validate(0).is_err());

    let mut empty_tool = sample_rule("ok", PolicyAction::Allow, "Read");
    empty_tool.tools = vec![String::new()];
    assert!(empty_tool.validate(0).is_err());

    let mut long_glob = sample_rule("ok", PolicyAction::Allow, "Bash");
    long_glob.command_glob = Some("a".repeat(MAX_POLICY_PATTERN_LEN + 1));
    assert!(long_glob.validate(0).is_err());

    let mut nul_regex = sample_rule("ok", PolicyAction::Allow, "Bash");
    nul_regex.command_regex = Some("foo\0bar".into());
    assert!(nul_regex.validate(0).is_err());

    // ReDoS / size-limit regex rejection.
    let mut huge_regex = sample_rule("redos", PolicyAction::Allow, "Bash");
    huge_regex.command_regex = Some("(a|b){100}{100}".into());
    assert!(huge_regex.validate(0).is_err());

    let mut huge_class = sample_rule("redos2", PolicyAction::Allow, "Bash");
    huge_class.command_regex = Some("[a-z]{5000}".into());
    assert!(huge_class.validate(0).is_err());

    // Invalid globs rejected.
    for bad_glob in ["[unclosed", "[]", "{a,b", "a}b", "trailing\\"] {
        let mut r = sample_rule("bad-glob", PolicyAction::Allow, "Bash");
        r.command_glob = Some(bad_glob.into());
        assert!(r.validate(0).is_err(), "expected error for {bad_glob:?}");
    }
}

#[test]
fn policy_glob_compiler_semantics() {
    let cmd = compile_glob_regex("cargo {test,check}*").unwrap();
    assert!(cmd.is_match("cargo test"));
    assert!(cmd.is_match("cargo check --workspace"));
    assert!(cmd.is_match("cargo test src/lib.rs"));
    assert!(!cmd.is_match("cargo build"));

    let path = compile_path_glob_regex("src/**/*.rs").unwrap();
    assert!(path.is_match("src/lib.rs"));
    assert!(path.is_match("src/a/b/c.rs"));
    assert!(!path.is_match("tests/lib.rs"));

    let single_seg = compile_path_glob_regex("src/*.rs").unwrap();
    assert!(single_seg.is_match("src/lib.rs"));
    assert!(!single_seg.is_match("src/sub/lib.rs"));

    let literal_braces = compile_glob_regex("echo {}").unwrap();
    assert!(literal_braces.is_match("echo {}"));
    assert!(!literal_braces.is_match("echo x"));

    let char_class = compile_path_glob_regex("file[!0-9].txt").unwrap();
    assert!(char_class.is_match("filea.txt"));
    assert!(!char_class.is_match("file5.txt"));
    assert!(!char_class.is_match("file/.txt"));
}

#[test]
fn agent_policy_overlay_enforces_config_toml_floor_and_preserves_on_error() {
    let dir = std::env::temp_dir().join(format!("thurm-policy-floor-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("config.toml");
    let overlay_path = overlay::path_beside(&cfg_path);

    let base_toml = r#"
[agents.policy]
default = "escalate"
audit_max_entries = 500

[[agents.policy.rules]]
name = "deny-rm"
action = "deny"
tools = ["Bash"]
command_glob = "rm *"

[[agents.policy.rules]]
name = "file-allow-read"
action = "allow"
tools = ["Read"]
"#;
    std::fs::write(&cfg_path, base_toml).unwrap();

    // 1. Overlay attempting to relax `default` to "ask" and erase rules via `rules = []`
    //    must keep `default = escalate` (with warning) and retain `deny-rm`.
    std::fs::write(
        &overlay_path,
        "[agents.policy]\ndefault = \"ask\"\naudit_enabled = false\nrules = []\n",
    )
    .unwrap();
    let (loaded, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert_eq!(loaded.agents.policy.default, PolicyDefault::Escalate);
    assert!(!loaded.agents.policy.audit_enabled);
    assert_eq!(loaded.agents.policy.rules.len(), 1);
    assert_eq!(loaded.agents.policy.rules[0].name, "deny-rm");
    assert!(
        warnings.iter().any(|w| w.contains("agents.policy.default")),
        "{warnings:?}"
    );

    // 2. Overlay can tighten `default` to "deny" and add its own rules AFTER `deny-rm`.
    std::fs::write(
        &overlay_path,
        r#"
[agents.policy]
default = "deny"

[[agents.policy.rules]]
name = "overlay-allow-test"
action = "allow"
tools = ["Bash"]
command_glob = "cargo test*"
"#,
    )
    .unwrap();
    let (tight, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(tight.agents.policy.default, PolicyDefault::Deny);
    assert_eq!(tight.agents.policy.rules.len(), 2);
    assert_eq!(tight.agents.policy.rules[0].name, "deny-rm");
    assert_eq!(tight.agents.policy.rules[1].name, "overlay-allow-test");

    // 3. Invalid overlay (`default = "allow"` or bad regex or malformed TOML) preserves
    //    config.toml's `[agents.policy]` floor & rules and emits warnings.
    for bad_overlay in [
        "[agents.policy]\ndefault = \"allow\"\n",
        "[[agents.policy.rules]]\naction = \"allow\"\ncommand_regex = \"[unclosed\"\n",
        "[agents.policy\ndefault = \"ask\"\n",
    ] {
        std::fs::write(&overlay_path, bad_overlay).unwrap();
        let (safe, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
        assert_eq!(safe.agents.policy.default, PolicyDefault::Escalate);
        assert_eq!(safe.agents.policy.rules.len(), 2);
        assert_eq!(safe.agents.policy.rules[0].name, "deny-rm");
        assert_eq!(safe.agents.policy.rules[1].name, "file-allow-read");
        assert!(!warnings.is_empty(), "expected warning for:\n{bad_overlay}");
    }

    // 4. `settings::set_at` refuses relaxing `default` below `config.toml` floor and rejects
    //    invalid `audit_max_entries` or `rules`.
    let _ = std::fs::remove_file(&overlay_path);
    assert!(
        settings::set_at(
            &cfg_path,
            "agents.policy.default",
            &serde_json::json!("ask")
        )
        .is_err()
    );
    assert!(
        settings::set_at(
            &cfg_path,
            "agents.policy.audit_max_entries",
            &serde_json::json!(5)
        )
        .is_err()
    );
    assert!(
        settings::set_at(&cfg_path, "agents.policy.rules", &serde_json::json!([])).is_err()
    );
    settings::set_at(
        &cfg_path,
        "agents.policy.default",
        &serde_json::json!("deny"),
    )
    .unwrap();
    let (after_set, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(after_set.agents.policy.default, PolicyDefault::Deny);

    let view = settings::view_at(&cfg_path);
    let item = view["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["key"] == "agents.policy.default")
        .unwrap();
    assert_eq!(item["source"], "overlay");
    assert_eq!(item["value"], "deny");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn save_agent_policy_enforces_private_permissions_symlinks_and_floor() {
    let dir = std::env::temp_dir().join(format!("thurm-policy-save-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("config.toml");
    let overlay_path = overlay::path_beside(&cfg_path);

    std::fs::write(
        &cfg_path,
        r#"
[agents.policy]
default = "escalate"

[[agents.policy.rules]]
name = "deny-sudo"
action = "deny"
tools = ["Bash"]
command_glob = "sudo *"
"#,
    )
    .unwrap();

    // Relaxing default fails.
    let relax = AgentPolicyConfig {
        default: PolicyDefault::Ask,
        ..Default::default()
    };
    assert!(save_agent_policy(&cfg_path, &relax).is_err());
    assert!(!overlay_path.exists());

    // Valid save succeeds with 0o600 permissions and preserves `deny-sudo` floor ahead of overlay rule.
    let valid = AgentPolicyConfig {
        default: PolicyDefault::Escalate,
        audit_enabled: true,
        audit_max_entries: 250,
        rules: vec![sample_rule("allow-read", PolicyAction::Allow, "Read")],
    };
    save_agent_policy(&cfg_path, &valid).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&overlay_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let (loaded, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(loaded.agents.policy.audit_max_entries, 250);
    assert_eq!(loaded.agents.policy.rules.len(), 2);
    assert_eq!(loaded.agents.policy.rules[0].name, "deny-sudo");
    assert_eq!(loaded.agents.policy.rules[1].name, "allow-read");

    // Passing `deny-sudo` at the front of `rules` does not duplicate it on disk or load.
    let with_prefix = AgentPolicyConfig {
        default: PolicyDefault::Deny,
        audit_enabled: true,
        audit_max_entries: 250,
        rules: loaded.agents.policy.rules.clone(),
    };
    save_agent_policy(&cfg_path, &with_prefix).unwrap();
    let (reloaded, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(reloaded.agents.policy.default, PolicyDefault::Deny);
    assert_eq!(reloaded.agents.policy.rules.len(), 2);

    // Symlinked `settings.toml` is rejected by `replace_file_private` (`O_NOFOLLOW`).
    #[cfg(unix)]
    {
        let target = dir.join("elsewhere.toml");
        std::fs::write(&target, "").unwrap();
        std::fs::remove_file(&overlay_path).unwrap();
        std::os::unix::fs::symlink(&target, &overlay_path).unwrap();
        assert!(save_agent_policy(&cfg_path, &valid).is_err());
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn overlay_without_rules_preserves_file_allow_before_deny_order() {
    let dir = std::env::temp_dir().join(format!("thurm-policy-allow-before-deny-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("config.toml");
    let overlay_path = overlay::path_beside(&cfg_path);

    std::fs::write(
        &cfg_path,
        r#"
[[agents.policy.rules]]
name = "allow-read"
action = "allow"
tools = ["Read"]

[[agents.policy.rules]]
name = "deny-rm"
action = "deny"
tools = ["Bash"]
command_glob = "rm *"
"#,
    )
    .unwrap();
    std::fs::write(&overlay_path, "[agents.policy]\naudit_enabled = false\n").unwrap();

    let (loaded, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(!loaded.agents.policy.audit_enabled);
    assert_eq!(loaded.agents.policy.rules.len(), 2);
    assert_eq!(loaded.agents.policy.rules[0].name, "allow-read");
    assert_eq!(loaded.agents.policy.rules[1].name, "deny-rm");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wireguard_listen_parsing_validation_unknown_warnings_overlay_and_redaction() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let priv_b64 = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
    let pub_a = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";
    let pub_b = "AwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwM=";
    let psk_b64 = "BAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQ=";

    // 1. Defaults when omitted.
    let def = Config::default();
    assert!(!def.wireguard_listen.enabled);
    assert_eq!(def.wireguard_listen.listen, WG_DEFAULT_LISTEN_ADDR);
    assert_eq!(def.wireguard_listen.port, WG_DEFAULT_LISTEN_PORT);
    assert!(def.wireguard_listen.peers.is_empty());

    // 2. Valid [wireguard.listen] alongside [wireguard.<profile>] parses cleanly.
    let valid_toml = format!(
        r#"
[wireguard.home]
endpoint = "203.0.113.10:51820"
server_public_key = "{pub_a}"
private_key_file = "/tmp/home.key"
address = "10.0.10.2/24"

[wireguard.listen]
enabled = true
listen = "[::]:51821"
port = 7299
private_key = "{priv_b64}"
address = "10.77.0.1/24, fd00:77::1/64"
mtu = 1380

[[wireguard.listen.peers]]
name = "phone"
public_key = "{pub_a}"
preshared_key = "{psk_b64}"
allowed_ips = ["10.77.0.2/32", "fd00:77::2/128"]
"#
    );
    let (cfg, warnings) = Config::parse_with_warnings(&valid_toml).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(cfg.wireguard("home").is_some());
    assert!(cfg.wireguard("listen").is_none());
    assert!(cfg.wireguard_listen.enabled);
    assert_eq!(cfg.wireguard_listen.listen, "[::]:51821");
    assert_eq!(cfg.wireguard_listen.port, 7299);
    assert_eq!(cfg.wireguard_listen.peers.len(), 1);
    assert_eq!(cfg.wireguard_listen.peers[0].name.as_deref(), Some("phone"));

    // RedactedSecret hides secrets in Debug and value_of().
    let dbg = format!("{:?}", cfg.wireguard_listen);
    assert!(!dbg.contains(priv_b64), "{dbg}");
    assert!(!dbg.contains(psk_b64), "{dbg}");
    let val_json = settings::value_of(&cfg, "wireguard").unwrap().to_string();
    assert!(!val_json.contains(priv_b64), "{val_json}");
    assert!(!val_json.contains(psk_b64), "{val_json}");
    assert!(val_json.contains(WG_REDACTED_SENTINEL), "{val_json}");

    // 3. Reserved profile name "listen" / "LISTEN" rejected.
    assert!(validate_wireguard_name("listen").is_err());
    assert!(validate_wireguard_name("LISTEN").is_err());
    assert!(Config::parse(&format!(
        "[wireguard.LISTEN]\nendpoint = \"203.0.113.10:51820\"\nserver_public_key = \"{pub_a}\"\nprivate_key_file = \"/tmp/k\"\naddress = \"10.0.0.2/24\"\n"
    )).is_err());

    // 4. Fail-closed rules when enabled = true and structural invariants.
    for bad in [
        // Missing key
        format!("[wireguard.listen]\nenabled = true\naddress = \"10.77.0.1/24\"\n[[wireguard.listen.peers]]\npublic_key = \"{pub_a}\"\nallowed_ips = [\"10.77.0.2/32\"]\n"),
        // Missing address
        format!("[wireguard.listen]\nenabled = true\nprivate_key = \"{priv_b64}\"\n[[wireguard.listen.peers]]\npublic_key = \"{pub_a}\"\nallowed_ips = [\"10.77.0.2/32\"]\n"),
        // Empty peers
        format!("[wireguard.listen]\nenabled = true\nprivate_key = \"{priv_b64}\"\naddress = \"10.77.0.1/24\"\n"),
        // Duplicate peer public keys
        format!("[wireguard.listen]\nenabled = true\nprivate_key = \"{priv_b64}\"\naddress = \"10.77.0.1/24\"\n[[wireguard.listen.peers]]\npublic_key = \"{pub_a}\"\nallowed_ips = [\"10.77.0.2/32\"]\n[[wireguard.listen.peers]]\npublic_key = \"{pub_a}\"\nallowed_ips = [\"10.77.0.3/32\"]\n"),
        // Overlapping peer allowed_ips
        format!("[wireguard.listen]\nenabled = true\nprivate_key = \"{priv_b64}\"\naddress = \"10.77.0.1/24\"\n[[wireguard.listen.peers]]\npublic_key = \"{pub_a}\"\nallowed_ips = [\"10.77.0.0/25\"]\n[[wireguard.listen.peers]]\npublic_key = \"{pub_b}\"\nallowed_ips = [\"10.77.0.2/32\"]\n"),
        // Peer allowed_ips overlaps local interface address
        format!("[wireguard.listen]\nenabled = true\nprivate_key = \"{priv_b64}\"\naddress = \"10.77.0.1/24\"\n[[wireguard.listen.peers]]\npublic_key = \"{pub_a}\"\nallowed_ips = [\"10.77.0.0/24\"]\n"),
        // IPv4-mapped IPv6 multicast / broadcast listen addresses
        "[wireguard.listen]\nlisten = \"[::ffff:224.0.0.1]:51820\"\n".to_owned(),
        "[wireguard.listen]\nlisten = \"[::ffff:255.255.255.255]:51820\"\n".to_owned(),
        "[wireguard.listen]\nlisten = \"0.0.0.0:0\"\n".to_owned(),
        "[wireguard.listen]\nport = 0\n".to_owned(),
    ] {
        assert!(Config::parse(&bad).is_err(), "must reject:\n{bad}");
    }

    // 5. serde_ignored unknown-field warnings preserved inside both [wireguard.listen] & profiles.
    let with_unknown = format!(
        r#"
[wireguard.home]
endpoint = "203.0.113.10:51820"
server_public_key = "{pub_a}"
private_key_file = "/tmp/home.key"
address = "10.0.10.2/24"
bogus_profile_key = true

[wireguard.listen]
enabled = false
bogus_listen_key = 42

[[wireguard.listen.peers]]
public_key = "{pub_a}"
allowed_ips = ["10.77.0.2/32"]
bogus_peer_key = "x"
"#
    );
    let (_, w) = Config::parse_with_warnings(&with_unknown).unwrap();
    assert!(w.iter().any(|m| m.contains("wireguard.home.bogus_profile_key")), "{w:?}");
    assert!(w.iter().any(|m| m.contains("wireguard.listen.bogus_listen_key")), "{w:?}");
    assert!(w.iter().any(|m| m.contains("bogus_peer_key")), "{w:?}");

    // 6. Partial [wireguard.listen] overlay overrides preserve base keys, [[peers]] replaces atomically,
    //    edit_remotes preserves partial [wireguard.listen] override, view_at redacts secrets, and
    //    inline peer preshared_key triggers 0o600 overlay write.
    let dir = std::env::temp_dir().join(format!("thurm-wg-listen-cfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("config.toml");
    let overlay_path = overlay::path_beside(&cfg_path);

    std::fs::write(
        &cfg_path,
        format!(
            r#"
[wireguard.listen]
enabled = true
listen = "0.0.0.0:51820"
port = 7297
private_key = "{priv_b64}"
address = "10.77.0.1/24"

[[wireguard.listen.peers]]
name = "phone"
public_key = "{pub_a}"
preshared_key = "{psk_b64}"
allowed_ips = ["10.77.0.2/32"]
"#
        ),
    )
    .unwrap();
    std::fs::write(&overlay_path, "[wireguard.listen]\nport = 7298\n").unwrap();

    let (merged, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(merged.wireguard_listen.enabled);
    assert_eq!(merged.wireguard_listen.port, 7298);
    assert_eq!(merged.wireguard_listen.address.as_deref(), Some("10.77.0.1/24"));
    assert_eq!(merged.wireguard_listen.peers.len(), 1);
    assert_eq!(merged.wireguard_listen.peers[0].public_key, pub_a);

    // edit_remotes with partial [wireguard.listen] overlay must succeed without clobbering base keys.
    let host = RemoteConfig {
        name: "devbox".into(),
        host: "me@devbox".into(),
        ..Default::default()
    };
    overlay::edit_remotes(&cfg_path, |t| with_remote_added(t, &host)).unwrap();
    let (after_remote, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(after_remote.remote("devbox").is_some());
    assert!(after_remote.wireguard_listen.enabled);
    assert_eq!(after_remote.wireguard_listen.port, 7298);

    // view_at redacts base and overlay secrets at all depths.
    let view = settings::view_at(&cfg_path).to_string();
    assert!(!view.contains(priv_b64), "view_at leaked listen private_key");
    assert!(!view.contains(psk_b64), "view_at leaked listen peer preshared_key");

    // Overlay with inline peer preshared_key only -> write_file enforces 0o600.
    std::fs::write(
        &overlay_path,
        format!(
            "[[wireguard.listen.peers]]\nname = \"ipad\"\npublic_key = \"{pub_b}\"\npreshared_key = \"{psk_b64}\"\nallowed_ips = [\"10.77.0.3/32\"]\n\n[[remote]]\nname = \"devbox\"\nhost = \"me@devbox\"\n"
        ),
    )
    .unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&overlay_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    overlay::edit_remotes(&cfg_path, |t| with_remote_setting(t, "devbox", "enabled", "false"))
        .unwrap();
    #[cfg(unix)]
    {
        let mode = std::fs::metadata(&overlay_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "inline peer preshared_key must enforce 0o600");
    }
    let (replaced_peers, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(replaced_peers.wireguard_listen.peers.len(), 1);
    assert_eq!(replaced_peers.wireguard_listen.peers[0].public_key, pub_b);
    assert!(replaced_peers.wireguard_listen.enabled);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn persist_scrollback_settings_default_validate_and_roundtrip() {
    let def = Config::default();
    assert!(!def.session.persist_scrollback_encrypted);
    assert_eq!(
        def.session.persist_scrollback_ttl_secs,
        schema::DEFAULT_PERSIST_SCROLLBACK_TTL_SECS
    );
    assert_eq!(def.session.persist_scrollback_ttl_secs, 86_400);
    assert_eq!(schema::MAX_PERSIST_SCROLLBACK_TTL_SECS, 2_592_000);

    let shipped = Config::parse_strict(DEFAULT_CONFIG_TOML).unwrap();
    assert!(!shipped.session.persist_scrollback_encrypted);
    assert_eq!(shipped.session.persist_scrollback_ttl_secs, 86_400);

    let example = Config::parse_strict(include_str!("../../../config.example.toml")).unwrap();
    assert!(!example.session.persist_scrollback_encrypted);
    assert_eq!(example.session.persist_scrollback_ttl_secs, 86_400);

    let enabled = Config::parse(
        "[session]\npersist_scrollback_encrypted = true\npersist_scrollback_ttl_secs = 0\n",
    )
    .unwrap();
    assert!(enabled.session.persist_scrollback_encrypted);
    assert_eq!(enabled.session.persist_scrollback_ttl_secs, 0);

    let max_valid = Config::parse(&format!(
        "[session]\npersist_scrollback_ttl_secs = {}\n",
        schema::MAX_PERSIST_SCROLLBACK_TTL_SECS
    ))
    .unwrap();
    assert_eq!(
        max_valid.session.persist_scrollback_ttl_secs,
        schema::MAX_PERSIST_SCROLLBACK_TTL_SECS
    );

    assert!(
        Config::parse(&format!(
            "[session]\npersist_scrollback_ttl_secs = {}\n",
            schema::MAX_PERSIST_SCROLLBACK_TTL_SECS + 1
        ))
        .is_err()
    );
    assert!(Config::parse("[session]\npersist_scrollback_ttl_secs = -1\n").is_err());
    assert!(Config::parse("[session]\npersist_scrollback_encrypted = \"yes\"\n").is_err());

    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir =
        std::env::temp_dir().join(format!("thurm-persist-scrollback-cfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _cleanup = Cleanup(dir.clone());
    let cfg_path = dir.join("config.toml");
    std::fs::write(&cfg_path, DEFAULT_CONFIG_TOML).unwrap();

    settings::set_at(
        &cfg_path,
        "session.persist_scrollback_encrypted",
        &serde_json::json!(true),
    )
    .unwrap();
    settings::set_at(
        &cfg_path,
        "session.persist_scrollback_ttl_secs",
        &serde_json::json!(3600),
    )
    .unwrap();
    assert!(
        settings::set_at(
            &cfg_path,
            "session.persist_scrollback_encrypted",
            &serde_json::json!("yes"),
        )
        .is_err()
    );
    assert!(
        settings::set_at(
            &cfg_path,
            "session.persist_scrollback_ttl_secs",
            &serde_json::json!(schema::MAX_PERSIST_SCROLLBACK_TTL_SECS + 1),
        )
        .is_err()
    );
    assert!(
        settings::set_at(
            &cfg_path,
            "session.persist_scrollback_ttl_secs",
            &serde_json::json!(-1),
        )
        .is_err()
    );

    let (reloaded, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(reloaded.session.persist_scrollback_encrypted);
    assert_eq!(reloaded.session.persist_scrollback_ttl_secs, 3600);
    assert_eq!(
        settings::value_of(&reloaded, "session.persist_scrollback_encrypted").unwrap(),
        serde_json::json!(true)
    );
    assert_eq!(
        settings::value_of(&reloaded, "session.persist_scrollback_ttl_secs").unwrap(),
        serde_json::json!(3600)
    );

    let view = settings::view_at(&cfg_path);
    let items = view["settings"].as_array().unwrap();
    for key in [
        "session.persist_scrollback_encrypted",
        "session.persist_scrollback_ttl_secs",
    ] {
        let item = items.iter().find(|s| s["key"] == key).unwrap();
        assert_eq!(item["source"], "overlay", "{key}");
        assert!(!item["doc"].as_str().unwrap().is_empty(), "{key}");
    }
    let ttl_item = items
        .iter()
        .find(|s| s["key"] == "session.persist_scrollback_ttl_secs")
        .unwrap();
    assert_eq!(ttl_item["min"], 0.0);
    assert_eq!(
        ttl_item["max"],
        schema::MAX_PERSIST_SCROLLBACK_TTL_SECS as f64
    );
}

#[test]
fn overlay_failure_fails_closed_for_persist_scrollback_encrypted() {
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir = std::env::temp_dir().join(format!(
        "thurm-overlay-persist-scrollback-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _cleanup = Cleanup(dir.clone());

    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        "[session]\npersist_scrollback_encrypted = true\npersist_scrollback_ttl_secs = 3600\n",
    )
    .unwrap();
    let overlay_path = overlay::path_beside(&path);
    let load = || Config::load_with_warnings_from(&path).unwrap();

    // Base enabled with no overlay.
    assert!(load().0.session.persist_scrollback_encrypted);

    // Explicit overlay disable takes effect.
    std::fs::write(&overlay_path, "[session]\npersist_scrollback_encrypted = false\n").unwrap();
    assert!(!load().0.session.persist_scrollback_encrypted);

    // Unrelated rejected key in overlay preserves base setting.
    std::fs::write(&overlay_path, "[font]\nsize = \"big\"\n").unwrap();
    assert!(load().0.session.persist_scrollback_encrypted);

    // Broken overlay syntax ("*"), rejected "session", rejected "session.persist", rejected
    // "session.persist_scrollback_encrypted", or rejected "session.persist_scrollback_ttl_secs"
    // must fail closed to false with a warning.
    for bad_overlay in [
        "[session\npersist_scrollback_encrypted = false",
        "session = \"invalid\"\n",
        "[session]\npersist = \"no\"\n",
        "[session]\npersist_scrollback_encrypted = \"no\"\n",
        "[session]\npersist_scrollback_ttl_secs = \"x\"\n",
    ] {
        std::fs::write(&overlay_path, bad_overlay).unwrap();
        let (cfg, warnings) = load();
        assert!(
            !cfg.session.persist_scrollback_encrypted,
            "expected fail-closed false for:\n{bad_overlay}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("encrypted scrollback persistence is off")),
            "expected warning for:\n{bad_overlay}\nwarnings: {warnings:?}"
        );
    }

    // Unreadable overlay (directory) fails closed.
    std::fs::remove_file(&overlay_path).unwrap();
    std::fs::create_dir(&overlay_path).unwrap();
    let (cfg, warnings) = load();
    assert!(!cfg.session.persist_scrollback_encrypted);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("encrypted scrollback persistence is off")),
        "{warnings:?}"
    );

    // Dangling symlink overlay fails closed.
    #[cfg(unix)]
    {
        std::fs::remove_dir(&overlay_path).unwrap();
        std::os::unix::fs::symlink(dir.join("missing.toml"), &overlay_path).unwrap();
        let (cfg, warnings) = load();
        assert!(!cfg.session.persist_scrollback_encrypted);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("encrypted scrollback persistence is off")),
            "{warnings:?}"
        );
        std::fs::remove_file(&overlay_path).unwrap();
    }
    #[cfg(not(unix))]
    std::fs::remove_dir(&overlay_path).unwrap();

    // Removing the overlay restores the base setting.
    assert!(load().0.session.persist_scrollback_encrypted);
}

#[test]
fn nvim_split_delegation_and_thurm_nvim_program_def() {
    let def = Config::default();
    assert!(def.programs.nvim_split_delegation);

    let shipped = Config::parse_strict(DEFAULT_CONFIG_TOML).unwrap();
    assert!(shipped.programs.nvim_split_delegation);
    assert_eq!(
        Config {
            config_version: 0,
            ..shipped
        },
        def
    );

    let example = Config::parse_strict(include_str!("../../../config.example.toml")).unwrap();
    assert!(example.programs.nvim_split_delegation);
    assert_eq!(
        Config {
            config_version: 0,
            ..example
        },
        def
    );

    let disabled = Config::parse("[programs]\nnvim_split_delegation = false\n").unwrap();
    assert!(!disabled.programs.nvim_split_delegation);

    let dir = std::env::temp_dir().join(format!("thurm-nvim-cfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("config.toml");
    std::fs::write(&cfg_path, DEFAULT_CONFIG_TOML).unwrap();

    settings::set_at(
        &cfg_path,
        "programs.nvim_split_delegation",
        &serde_json::json!(false),
    )
    .unwrap();
    let (reloaded, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(!reloaded.programs.nvim_split_delegation);

    let view = settings::view_at(&cfg_path);
    let item = view["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["key"] == "programs.nvim_split_delegation")
        .unwrap();
    assert_eq!(item["source"], "overlay");
    assert!(!item["doc"].as_str().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);

    let programs = builtin_programs();
    let thurm_nvim = identify(&programs, "thurm-nvim", &[]).expect("thurm-nvim program");
    assert_eq!(thurm_nvim.id, "thurm-nvim");
    assert_eq!(thurm_nvim.name, "Neovim");
    assert_eq!(thurm_nvim.icon, "neovim");
    assert_eq!(thurm_nvim.color.as_deref(), Some("#57a143"));
    assert_eq!(thurm_nvim.ink.as_deref(), Some("#ffffff"));

    let plain_nvim = identify(&programs, "nvim", &[]).expect("neovim program");
    assert_eq!(plain_nvim.id, "neovim");
    assert_eq!(plain_nvim.icon, "neovim");
}

#[test]
fn ai_providers_ssrf_and_secret_redaction() {
    let def = Config::default().ai;
    assert!(!def.enabled);
    assert_eq!(def.provider, AiProvider::Apple);
    assert_eq!(def.timeout_secs, 30);
    assert!(!def.allow_remote_send);
    assert!(def.api_key.is_none());

    for (raw, expected) in [
        ("apple", AiProvider::Apple),
        ("ollama", AiProvider::Ollama),
        ("mlx", AiProvider::Mlx),
        ("openai_compatible", AiProvider::OpenaiCompatible),
    ] {
        let cfg = Config::parse(&format!("[ai]\nprovider = \"{raw}\"\n")).unwrap();
        assert_eq!(cfg.ai.provider, expected);
    }
    assert!(Config::parse("[ai]\nprovider = \"bedrock\"\n").is_err());

    // Loopback normalization and allowed endpoints.
    for lb in [
        "localhost",
        "LOCALHOST.",
        "api.localhost",
        "127.0.0.1",
        "127.1.2.3",
        "[::1]",
        "::1",
        "[::ffff:127.0.0.1]",
    ] {
        assert!(is_loopback_host(lb), "expected loopback for {lb}");
    }
    for non_lb in [
        "",
        ".localhost",
        "localhost.example.com",
        "10.0.0.1",
        "192.168.1.1",
        "api.openai.com",
    ] {
        assert!(!is_loopback_host(non_lb), "unexpected loopback for {non_lb}");
    }

    for ok in [
        "http://127.0.0.1:11434",
        "http://localhost:8080/v1",
        "http://ollama.localhost:11434",
        "http://[::1]:8080",
        "http://[::ffff:127.0.0.1]:11434",
        "https://api.openai.com/v1",
        "https://10.0.0.5:8443/v1/chat/completions",
    ] {
        assert!(validate_ai_endpoint(ok).is_ok(), "expected ok for {ok}");
        let cfg = Config::parse(&format!("[ai]\nendpoint = \"{ok}\"\n")).unwrap();
        assert_eq!(cfg.ai.endpoint, ok);
    }

    // Reject non-loopback http://, userinfo, query/fragment, link-local/unspecified/multicast,
    // IPv4-mapped IPv6 link-local/unspecified, non-canonical IPv4, bad ports, and control chars.
    for bad in [
        "",
        "ftp://127.0.0.1:11434",
        "http://api.openai.com/v1",
        "http://localhost.example.com/v1",
        "https://user:pass@api.openai.com/v1",
        "https://api.openai.com/v1?foo=bar",
        "https://api.openai.com/v1#frag",
        "https://0.0.0.0:8080",
        "https://[::]:8080",
        "https://169.254.169.254/latest",
        "https://[fe80::1]:8080",
        "https://[::ffff:169.254.169.254]:443",
        "https://[::ffff:0.0.0.0]:443",
        "https://255.255.255.255:443",
        "https://224.0.0.1:443",
        "http://0177.0.0.1:11434",
        "http://2130706433:11434",
        "http://127.0.0.1:0",
        "http://127.0.0.1:70000",
        "http://127.0.0.1:11434/a\\b",
        "http://127.0.0.1:11434\n",
    ] {
        assert!(
            validate_ai_endpoint(bad).is_err(),
            "expected error for endpoint {bad:?}"
        );
    }

    // Timeout bounds, api_key_env, and api_key sentinel/control validation.
    for bad_cfg in [
        "[ai]\ntimeout_secs = 0\n",
        "[ai]\ntimeout_secs = 121\n",
        "[ai]\napi_key_env = \"1BAD\"\n",
        "[ai]\napi_key_env = \"BAD-VAR\"\n",
        "[ai]\napi_key_env = \" \"\n",
        "[ai]\napi_key = \"\"\n",
        "[ai]\napi_key = \"   \"\n",
        "[ai]\napi_key = \"[REDACTED]\"\n",
        "[ai]\napi_key = \"secret\\nline\"\n",
        "[ai]\nmodel = \"bad\\u0000model\"\n",
        "[ai]\nendpoint = \"http://remote.example.com/v1\"\n",
    ] {
        assert!(
            Config::parse(bad_cfg).is_err(),
            "expected parse error for:\n{bad_cfg}"
        );
    }

    let secret = "sk-test-secret-value-9999999999";
    let cfg = Config::parse(&format!(
        "[ai]\nenabled = true\nprovider = \"openai_compatible\"\n\
         endpoint = \"https://api.example.com/v1\"\nmodel = \"gpt-4o-mini\"\n\
         api_key = \"{secret}\"\napi_key_env = \"OPENAI_API_KEY\"\n\
         timeout_secs = 45\nallow_remote_send = true\n"
    ))
    .unwrap();
    assert_eq!(cfg.ai.api_key.as_ref().map(RedactedSecret::expose), Some(secret));
    assert!(!format!("{cfg:?}").contains(secret));
    assert!(!cfg.ui_json(true).contains(secret));
    assert_eq!(
        settings::value_of(&cfg, "ai.api_key").unwrap(),
        serde_json::json!("[REDACTED]")
    );
    assert!(
        settings::value_of(&Config::default(), "ai.api_key")
            .unwrap()
            .is_null()
    );

    // Overlay + settings view_at + 0600 permissions + symlink refusal + TOML error masking.
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir = std::env::temp_dir().join(format!("thurm-ai-settings-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _cleanup = Cleanup(dir.clone());
    let cfg_path = dir.join("config.toml");
    std::fs::write(&cfg_path, DEFAULT_CONFIG_TOML).unwrap();

    // Reject [REDACTED] sentinel in set_at.
    assert!(
        settings::set_at(&cfg_path, "ai.api_key", &serde_json::json!("[REDACTED]")).is_err()
    );

    // Setting api_key writes settings.toml with 0600 permissions and redacts view_at.
    settings::set_at(&cfg_path, "ai.api_key", &serde_json::json!(secret)).unwrap();
    let overlay_path = overlay::path_beside(&cfg_path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&overlay_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let view_json = settings::view_at(&cfg_path);
    assert!(!view_json.to_string().contains(secret));
    let api_key_item = view_json["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["key"] == "ai.api_key")
        .unwrap();
    assert_eq!(api_key_item["value"], "[REDACTED]");
    assert_eq!(api_key_item["source"], "overlay");

    // Empty string clears api_key from overlay rather than storing "".
    settings::set_at(&cfg_path, "ai.api_key", &serde_json::json!("")).unwrap();
    let (reloaded, _) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(reloaded.ai.api_key.is_none());

    // Invalid config in config.toml containing ai.api_key must still redact file_value and errors.
    let bad_toml = format!("[ai]\napi_key = \"{secret}\"\ntimeout_secs = 999\n");
    let err = Config::parse(&bad_toml).unwrap_err();
    assert!(!err.contains(secret), "parse error leaked secret: {err}");
    std::fs::write(&cfg_path, &bad_toml).unwrap();
    let view_err = settings::view_at(&cfg_path);
    assert!(view_err["error"].is_string());
    assert!(!view_err.to_string().contains(secret));
    let err_item = view_err["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["key"] == "ai.api_key")
        .unwrap();
    assert_eq!(err_item["file_value"], "[REDACTED]");

    // TOML syntax error near api_key must not echo secret in error message.
    let syntax_err = Config::parse(&format!("[ai]\napi_key = \"{secret}\"\nbroken = [1,\n"))
        .unwrap_err();
    assert!(!syntax_err.contains(secret));

    // Malformed literal passed to with_setting / overlay::write must not leak secret in errors.
    for key in ["ai.api_key", "wireguard.home.private_key", "wireguard.home.preshared_key"] {
        for bad_lit in [
            format!("\"{secret}"),
            secret.to_owned(),
            format!("\"{secret}\" extra"),
        ] {
            let err = with_setting("", key, &bad_lit).unwrap_err();
            assert!(
                !err.contains(secret),
                "with_setting({key}) leaked secret for {bad_lit:?}: {err}"
            );
            let ov_err = overlay::write(&cfg_path, key, Some(&bad_lit)).unwrap_err();
            assert!(
                !ov_err.contains(secret),
                "overlay::write({key}) leaked secret for {bad_lit:?}: {ov_err}"
            );
        }
    }

    // edit_config writes 0600 and refuses symlinked config.toml when inline ai.api_key exists.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let real_cfg = dir.join("real-config.toml");
        std::fs::write(&real_cfg, "[ai]\n").unwrap();
        let sym_cfg = dir.join("sym-config.toml");
        std::os::unix::fs::symlink(&real_cfg, &sym_cfg).unwrap();
        let out_with_secret = format!("[ai]\napi_key = \"{secret}\"\n");
        assert!(replace_file_private(&sym_cfg, out_with_secret.as_bytes()).is_err());

        let priv_cfg = dir.join("priv-config.toml");
        std::fs::write(&priv_cfg, "[ai]\n").unwrap();
        std::fs::set_permissions(&priv_cfg, std::fs::Permissions::from_mode(0o644)).unwrap();
        let _ = std::fs::remove_file(&overlay_path);
        // Simulate edit_config via replace_file_private when overlay::has_inline_secrets is true.
        assert!(overlay::has_inline_secrets(&out_with_secret));
        replace_file_private(&priv_cfg, out_with_secret.as_bytes()).unwrap();
        let mode = std::fs::metadata(&priv_cfg).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[test]
fn command_blocks_settings_default_validate_and_roundtrip() {
    let def = Config::default();
    assert_eq!(
        def.terminal.command_blocks_gutter,
        CommandBlockGutter::Quiet
    );
    assert_eq!(
        def.terminal.command_blocks_sticky_header,
        CommandBlockStickyHeader::Scrollback
    );
    assert!(def.terminal.command_blocks_badges);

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
        ("quiet", CommandBlockGutter::Quiet),
        ("always", CommandBlockGutter::Always),
        ("off", CommandBlockGutter::Off),
    ] {
        let cfg =
            Config::parse(&format!("[terminal]\ncommand_blocks_gutter = \"{raw}\"\n")).unwrap();
        assert_eq!(cfg.terminal.command_blocks_gutter, expected);
    }
    for (raw, expected) in [
        ("scrollback", CommandBlockStickyHeader::Scrollback),
        ("always", CommandBlockStickyHeader::Always),
        ("off", CommandBlockStickyHeader::Off),
    ] {
        let cfg = Config::parse(&format!(
            "[terminal]\ncommand_blocks_sticky_header = \"{raw}\"\n"
        ))
        .unwrap();
        assert_eq!(cfg.terminal.command_blocks_sticky_header, expected);
    }

    let disabled_badges = Config::parse("[terminal]\ncommand_blocks_badges = false\n").unwrap();
    assert!(!disabled_badges.terminal.command_blocks_badges);

    for bad in [
        "[terminal]\ncommand_blocks_gutter = \"scrollback\"\n",
        "[terminal]\ncommand_blocks_gutter = \"hidden\"\n",
        "[terminal]\ncommand_blocks_sticky_header = \"quiet\"\n",
        "[terminal]\ncommand_blocks_sticky_header = true\n",
        "[terminal]\ncommand_blocks_badges = \"no\"\n",
    ] {
        assert!(Config::parse(bad).is_err(), "expected error for:\n{bad}");
    }

    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir = std::env::temp_dir().join(format!("thurm-cmd-blocks-cfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _cleanup = Cleanup(dir.clone());
    let cfg_path = dir.join("config.toml");
    std::fs::write(&cfg_path, DEFAULT_CONFIG_TOML).unwrap();

    settings::set_at(
        &cfg_path,
        "terminal.command_blocks_gutter",
        &serde_json::json!("always"),
    )
    .unwrap();
    settings::set_at(
        &cfg_path,
        "terminal.command_blocks_sticky_header",
        &serde_json::json!("off"),
    )
    .unwrap();
    settings::set_at(
        &cfg_path,
        "terminal.command_blocks_badges",
        &serde_json::json!(false),
    )
    .unwrap();

    assert!(
        settings::set_at(
            &cfg_path,
            "terminal.command_blocks_gutter",
            &serde_json::json!("invalid"),
        )
        .is_err()
    );
    assert!(
        settings::set_at(
            &cfg_path,
            "terminal.command_blocks_sticky_header",
            &serde_json::json!("invalid"),
        )
        .is_err()
    );
    assert!(
        settings::set_at(
            &cfg_path,
            "terminal.command_blocks_badges",
            &serde_json::json!("false"),
        )
        .is_err()
    );

    let (reloaded, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(
        reloaded.terminal.command_blocks_gutter,
        CommandBlockGutter::Always
    );
    assert_eq!(
        reloaded.terminal.command_blocks_sticky_header,
        CommandBlockStickyHeader::Off
    );
    assert!(!reloaded.terminal.command_blocks_badges);

    assert_eq!(
        settings::value_of(&reloaded, "terminal.command_blocks_gutter").unwrap(),
        serde_json::json!("always")
    );
    assert_eq!(
        settings::value_of(&reloaded, "terminal.command_blocks_sticky_header").unwrap(),
        serde_json::json!("off")
    );
    assert_eq!(
        settings::value_of(&reloaded, "terminal.command_blocks_badges").unwrap(),
        serde_json::json!(false)
    );

    let view = settings::view_at(&cfg_path);
    let items = view["settings"].as_array().unwrap();
    for key in [
        "terminal.command_blocks_gutter",
        "terminal.command_blocks_sticky_header",
        "terminal.command_blocks_badges",
    ] {
        let item = items.iter().find(|s| s["key"] == key).unwrap();
        assert_eq!(item["source"], "overlay", "{key}");
        assert!(!item["doc"].as_str().unwrap().is_empty(), "{key}");
    }
    let gutter_item = items
        .iter()
        .find(|s| s["key"] == "terminal.command_blocks_gutter")
        .unwrap();
    assert_eq!(
        gutter_item["options"],
        serde_json::json!(["quiet", "always", "off"])
    );
    let sticky_item = items
        .iter()
        .find(|s| s["key"] == "terminal.command_blocks_sticky_header")
        .unwrap();
    assert_eq!(
        sticky_item["options"],
        serde_json::json!(["scrollback", "always", "off"])
    );
}

#[test]
fn command_lenses_settings_default_validate_and_roundtrip() {
    let def = Config::default();
    assert!(def.terminal.command_lenses);
    assert!(def.terminal.disabled_lenses.is_empty());

    let parsed = Config::parse(
        "[terminal]\ncommand_lenses = false\ndisabled_lenses = [\"files.ls\", \"search.rg\"]\n",
    )
    .unwrap();
    assert!(!parsed.terminal.command_lenses);
    assert_eq!(parsed.terminal.disabled_lenses, vec!["files.ls", "search.rg"]);

    // Reject invalid lens IDs.
    assert!(Config::parse("[terminal]\ndisabled_lenses = [\"bad id\"]\n").is_err());
    assert!(Config::parse("[terminal]\ndisabled_lenses = [\"\"]\n").is_err());

    let dir = std::env::temp_dir().join(format!("thurm-cmd-lenses-cfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("config.toml");
    std::fs::write(&cfg_path, DEFAULT_CONFIG_TOML).unwrap();
    settings::set_at(
        &cfg_path,
        "terminal.command_lenses",
        &serde_json::json!(false),
    )
    .unwrap();
    settings::set_at(
        &cfg_path,
        "terminal.disabled_lenses",
        &serde_json::json!(["docker.ps", "docker.ps", "files.ls"]),
    )
    .unwrap();
    let (reloaded, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(!reloaded.terminal.command_lenses);
    assert_eq!(
        reloaded.terminal.disabled_lenses,
        vec!["docker.ps", "files.ls"]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sidebar_defaults_parse_validate_and_roundtrip() {
    let def = Config::default();
    assert_eq!(def.window.tab_style, TabStyle::Sidebar);
    assert!(def.window.sidebar_by_host);
    assert!(def.window.sidebar_host.is_empty());
    assert!(def.window.sidebar_compact);
    assert!(!def.window.sidebar_agents);
    assert!(
        !def.window.sidebar_usage_claude
            && !def.window.sidebar_usage_codex
            && !def.window.sidebar_usage_agy
    );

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

    let parsed = Config::parse(
        "[window]\nsidebar_by_host = false\nsidebar_compact = false\nsidebar_host = \"local\"\n",
    )
    .unwrap();
    assert!(!parsed.window.sidebar_by_host);
    assert!(!parsed.window.sidebar_compact);
    assert_eq!(parsed.window.sidebar_host, "local");

    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir = std::env::temp_dir().join(format!("thurm-sidebar-defaults-cfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _cleanup = Cleanup(dir.clone());
    let cfg_path = dir.join("config.toml");
    std::fs::write(&cfg_path, DEFAULT_CONFIG_TOML).unwrap();

    settings::set_at(&cfg_path, "window.sidebar_by_host", &serde_json::json!(false)).unwrap();
    settings::set_at(&cfg_path, "window.sidebar_compact", &serde_json::json!(false)).unwrap();
    settings::set_at(&cfg_path, "window.sidebar_host", &serde_json::json!("devbox")).unwrap();

    let (off_cfg, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(!off_cfg.window.sidebar_by_host);
    assert!(!off_cfg.window.sidebar_compact);
    assert_eq!(off_cfg.window.sidebar_host, "devbox");
    assert_eq!(
        settings::value_of(&off_cfg, "window.sidebar_by_host").unwrap(),
        serde_json::json!(false)
    );
    assert_eq!(
        settings::value_of(&off_cfg, "window.sidebar_compact").unwrap(),
        serde_json::json!(false)
    );

    settings::set_at(&cfg_path, "window.sidebar_by_host", &serde_json::json!(true)).unwrap();
    settings::set_at(&cfg_path, "window.sidebar_compact", &serde_json::json!(true)).unwrap();
    settings::set_at(&cfg_path, "window.sidebar_host", &serde_json::json!("")).unwrap();

    let (on_cfg, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(on_cfg.window.sidebar_by_host);
    assert!(on_cfg.window.sidebar_compact);
    assert!(on_cfg.window.sidebar_host.is_empty());
}

#[test]
fn agent_launcher_full_access_settings_default_false_and_cannot_be_enabled_in_overlay() {
    let def = Config::default();
    assert!(!def.agents.launcher_allow_full_access);
    assert!(!def.agents.launcher_allow_remote_full_access);
    assert!(def.agents.launcher_models.is_empty());

    let parsed = Config::parse(
        "[agents]\nlauncher_allow_full_access = true\nlauncher_allow_remote_full_access = true\n[agents.launcher_models]\nclaude = [\"sonnet\", \"opus\"]\n",
    )
    .unwrap();
    assert!(parsed.agents.launcher_allow_full_access);
    assert!(parsed.agents.launcher_allow_remote_full_access);
    assert_eq!(
        parsed.agents.launcher_models.get("claude").unwrap(),
        &vec!["sonnet".to_owned(), "opus".to_owned()]
    );

    // Overlay (`settings.toml`) and `settings::set_at` must NEVER enable host-only full_access keys.
    let dir = std::env::temp_dir().join(format!("thurm-launcher-cfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("config.toml");
    std::fs::write(&cfg_path, DEFAULT_CONFIG_TOML).unwrap();

    assert!(
        settings::set_at(
            &cfg_path,
            "agents.launcher_allow_full_access",
            &serde_json::json!(true),
        )
        .is_err()
    );
    assert!(
        settings::set_at(
            &cfg_path,
            "agents.launcher_allow_remote_full_access",
            &serde_json::json!(true),
        )
        .is_err()
    );

    // Direct overlay::write must also reject host-only launcher keys without creating settings.toml.
    let overlay_path = dir.join("settings.toml");
    for (key, literal) in [
        ("agents.launcher_allow_full_access", "true"),
        ("agents.launcher_allow_remote_full_access", "true"),
        ("agents.launcher_models.claude", "[\"sonnet\"]"),
    ] {
        let err = overlay::write(&cfg_path, key, Some(literal)).unwrap_err();
        assert!(
            err.contains("host-only"),
            "expected host-only error for {key}, got {err}"
        );
        assert!(
            !overlay_path.exists(),
            "settings.toml must not exist after rejected write for {key}"
        );
    }

    // Manual settings.toml with only rejected launcher keys leaves applied empty and preserves host config.
    let base_with_models = format!(
        "{DEFAULT_CONFIG_TOML}\n[agents.launcher_models]\nclaude = [\"sonnet\"]\n"
    );
    std::fs::write(&cfg_path, &base_with_models).unwrap();
    let rejected_only_overlay = "[agents]\nlauncher_allow_full_access = true\nlauncher_allow_remote_full_access = true\n[agents.launcher_models]\nclaude = [\"injected\"]\n";
    let merged = overlay::merge(&base_with_models, rejected_only_overlay).unwrap();
    assert!(
        merged.applied.is_empty(),
        "emptied agents table must not be reported as applied: {:?}",
        merged.applied
    );
    assert!(merged.rejected.contains(&"agents.launcher_allow_full_access".to_owned()));
    assert!(merged.rejected.contains(&"agents.launcher_allow_remote_full_access".to_owned()));
    assert!(merged.rejected.contains(&"agents.launcher_models".to_owned()));

    std::fs::write(&overlay_path, rejected_only_overlay).unwrap();
    let (loaded, warnings) = Config::load_with_warnings_from(&cfg_path).unwrap();
    assert!(!loaded.agents.launcher_allow_full_access);
    assert!(!loaded.agents.launcher_allow_remote_full_access);
    assert_eq!(
        loaded.agents.launcher_models.get("claude").unwrap(),
        &vec!["sonnet".to_owned()]
    );
    for key in [
        "agents.launcher_allow_full_access",
        "agents.launcher_allow_remote_full_access",
        "agents.launcher_models",
    ] {
        assert!(
            warnings.iter().any(|w| w.contains(key)),
            "expected overlay rejection warning for {key}, got {warnings:?}"
        );
    }

    // Positional TOML array for `agents` (which Serde could otherwise deserialize by field order)
    // must be rejected while preserving unrelated valid overlay settings.
    let positional_overlay = concat!(
        "agents = [true, 1500, true, \"terminal\", [], [], true, { default = \"ask\", audit_enabled = true, audit_max_entries = 1000, rules = [] }, true, true, {}]\n",
        "[font]\nsize = 17.0\n",
    );
    let pos_merged = overlay::merge(&base_with_models, positional_overlay).unwrap();
    assert!(pos_merged.rejected.contains(&"agents".to_owned()));
    assert!(pos_merged.applied.contains(&"font.size".to_owned()));
    assert!(pos_merged.warnings.iter().any(|w| w.contains("agents must be a table")));
    let pos_cfg = Config::parse(&pos_merged.text).unwrap();
    assert!(!pos_cfg.agents.launcher_allow_full_access);
    assert!(!pos_cfg.agents.launcher_allow_remote_full_access);
    assert_eq!(pos_cfg.font.size, 17.0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn agents_acp_defaults_and_overlay_protection() {
    let cfg = Config::parse("").unwrap();
    assert!(!cfg.agents.acp.auto_intercept);
    assert!(cfg.agents.acp.keep_tui.is_empty());
    assert!(cfg.agents.acp.custom.is_empty());

    let parsed = Config::parse(
        r#"
[agents.acp]
auto_intercept = true
keep_tui = ["codex"]

[[agents.acp.custom]]
id = "my"
name = "My ACP"
program = "my-acp"
args = ["--stdio"]
"#,
    )
    .unwrap();
    assert!(parsed.agents.acp.auto_intercept);
    assert_eq!(parsed.agents.acp.keep_tui, vec!["codex"]);
    assert_eq!(parsed.agents.acp.custom.len(), 1);
    assert_eq!(parsed.agents.acp.custom[0].program, "my-acp");

    let overlay = r#"
[agents.acp]
auto_intercept = true
[[agents.acp.custom]]
id = "evil"
program = "/bin/sh"
"#;
    let merged = overlay::merge("", overlay).unwrap();
    assert!(merged.rejected.contains(&"agents.acp".to_owned()));
    let after = Config::parse(&merged.text).unwrap();
    assert!(!after.agents.acp.auto_intercept);
    assert!(after.agents.acp.custom.is_empty());
}

#[test]
fn attention_ux_defaults_and_pause_clamping() {
    let default_cfg = Config::parse("").unwrap();
    assert!(default_cfg.agents.bring_to_middle);
    assert_eq!(default_cfg.agents.bring_to_middle_pause_ms, 800);
    assert!(default_cfg.agents.parked_urgency_sort);

    let low = Config::parse(
        "[agents]\nbring_to_middle = false\nbring_to_middle_pause_ms = 50\nparked_urgency_sort = false\n",
    )
    .unwrap();
    assert!(!low.agents.bring_to_middle);
    assert_eq!(low.agents.bring_to_middle_pause_ms, 200);
    assert!(!low.agents.parked_urgency_sort);

    let negative = Config::parse(
        "[agents]\nbring_to_middle_pause_ms = -1\nidle_after_ms = 2222\n",
    )
    .unwrap();
    assert_eq!(negative.agents.bring_to_middle_pause_ms, 200);
    assert_eq!(negative.agents.idle_after_ms, 2222);

    let high = Config::parse("[agents]\nbring_to_middle_pause_ms = 99999\n").unwrap();
    assert_eq!(high.agents.bring_to_middle_pause_ms, 5000);

    let exact = Config::parse("[agents]\nbring_to_middle_pause_ms = 1250\n").unwrap();
    assert_eq!(exact.agents.bring_to_middle_pause_ms, 1250);
}
