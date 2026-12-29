use super::*;
use crate::Cli;
use clap::Parser;
use std::ops::Deref;
use std::os::unix::fs::PermissionsExt;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("thurm-migrate-{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn parse_clean(path: &Path) -> thurm_config::Config {
    let text = std::fs::read_to_string(path).unwrap();
    let (cfg, warnings) = thurm_config::Config::parse_with_warnings(&text).unwrap();
    assert!(
        warnings.is_empty(),
        "unexpected Config::parse_with_warnings warnings: {warnings:?}\n---\n{text}"
    );
    cfg
}

#[test]
fn ghostty_fixture_parses_and_maps_cleanly() {
    let dir = TempDir::new("ghostty");
    let ghostty_dir = dir.join("ghostty");
    std::fs::create_dir_all(&ghostty_dir).unwrap();
    let cfg_path = ghostty_dir.join("config");
    let out_path = dir.join("config.toml");

    std::fs::write(
        &cfg_path,
        r##"
# Ghostty configuration
font-family = "JetBrains Mono"
font-family = "Symbols Nerd Font"
font-family-bold = "JetBrains Mono ExtraBold"
font-size = 15.5
font-feature = -calt
font-thicken = true
font-thicken-strength = 180
theme = light:catppuccin-latte,dark:catppuccin-mocha
background = #1e1e2e
foreground = #cdd6f4
cursor-color = #f5e0dc
selection-background = #585b70
selection-foreground = #cdd6f4
palette = 0=#45475a
palette = 1=#f38ba8
bold-is-bright = true
background-opacity = 0.92
background-blur-radius = 1
window-padding-x = 12
window-padding-y = 10
macos-option-as-alt = left
cursor-style = bar
cursor-style-blink = true
scrollback-limit = 2500000
copy-on-select = clipboard
command = /opt/homebrew/bin/fish -l
keybind = cmd+shift+d=new_split:down
keybind = unconsumed:global:cmd+d=new_split:right
keybind = super+shift+t=new_tab
keybind = ctrl+alt+left=goto_split:left
keybind = cmd+k=unbind
"##,
    )
    .unwrap();

    let report = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Auto,
            path: Some(cfg_path),
            output: Some(out_path.clone()),
            apply: true,
            dry_run: false,
            overwrite: false,
        },
        None,
        None,
    )
    .unwrap();

    assert!(report.applied);
    assert_eq!(report.sources.len(), 1);
    assert_eq!(report.sources[0].tool, Tool::Ghostty);

    let parsed = parse_clean(&out_path);
    let default_ver = thurm_config::Config::parse(thurm_config::DEFAULT_CONFIG_TOML)
        .unwrap()
        .config_version;
    assert_eq!(parsed.config_version, default_ver);
    assert_eq!(parsed.font.family, "JetBrains Mono");
    assert_eq!(parsed.font.fallback, vec!["Symbols Nerd Font"]);
    assert_eq!(
        parsed.font.family_bold.as_deref(),
        Some("JetBrains Mono ExtraBold")
    );
    assert_eq!(parsed.font.size, 15.5);
    assert_eq!(parsed.font.features, vec!["-calt"]);
    assert!(parsed.font.thicken);
    assert_eq!(parsed.font.thicken_strength, 180);
    assert_eq!(
        parsed.colors.theme.as_deref(),
        Some("light:catppuccin-latte,dark:catppuccin-mocha")
    );
    assert_eq!(parsed.colors.background.as_deref(), Some("#1e1e2e"));
    assert_eq!(parsed.colors.foreground.as_deref(), Some("#cdd6f4"));
    // Partial palette does NOT pad trailing slots!
    assert_eq!(parsed.colors.palette, vec!["#45475a", "#f38ba8"]);
    assert!(parsed.colors.bold_is_bright);
    assert!((parsed.window.opacity - 0.92).abs() < 1e-6);
    // `background-blur-radius = 1` stays 1 (not boolean `true` -> 20).
    assert_eq!(parsed.window.blur, 1);
    assert_eq!(parsed.window.padding_x, 12.0);
    assert_eq!(parsed.window.padding_y, 10.0);
    assert_eq!(parsed.window.option_as_alt, thurm_config::OptionAsAlt::Left);
    assert_eq!(parsed.cursor.style, thurm_config::CursorStyle::Beam);
    assert!(parsed.cursor.blink);
    assert_eq!(parsed.terminal.scrollback, 25000);
    assert!(parsed.terminal.copy_on_select);
    assert_eq!(
        parsed.terminal.shell.as_deref(),
        Some(["/opt/homebrew/bin/fish".to_owned(), "-l".to_owned()].as_slice())
    );
    assert_eq!(
        parsed.keybindings.get("cmd+shift+d").map(String::as_str),
        Some("split_down")
    );
    assert_eq!(
        parsed.keybindings.get("cmd+d").map(String::as_str),
        Some("split_right")
    );
    assert_eq!(
        parsed.keybindings.get("cmd+shift+t").map(String::as_str),
        Some("new_tab")
    );
    assert_eq!(
        parsed.keybindings.get("ctrl+alt+left").map(String::as_str),
        Some("focus_left")
    );
    assert_eq!(
        parsed.keybindings.get("cmd+k").map(String::as_str),
        Some("none")
    );

    let mode = std::fs::metadata(&out_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn alacritty_fixture_parses_and_maps_cleanly() {
    let dir = TempDir::new("alacritty");
    let src = dir.join("alacritty.toml");
    let out = dir.join("config.toml");

    std::fs::write(
        &src,
        r##"
[font]
size = 13.5
normal = { family = "Berkeley Mono", style = "Regular" }
bold = { family = "Berkeley Mono Bold" }
offset = { x = 1, y = 0 }

[colors.primary]
background = "#101216"
foreground = "0xd8dee9"

[colors.cursor]
cursor = "#88c0d0"
text = "#2e3440"

[colors.selection]
text = "CellForeground"
background = "CellBackground"

[colors.normal]
black = "#3b4252"
red = "#bf616a"
green = "#a3be8c"
yellow = "#ebcb8b"
blue = "#81a1c1"
magenta = "#b48ead"
cyan = "#88c0d0"
white = "#e5e9f0"

[colors.bright]
black = "#4c566a"
red = "#bf616a"
green = "#a3be8c"
yellow = "#ebcb8b"
blue = "#81a1c1"
magenta = "#b48ead"
cyan = "#8fbcbb"
white = "#eceff4"

[colors]
draw_bold_text_with_bright_colors = true

[window]
opacity = 0.88
blur = true
padding = { x = 10, y = 8 }
dimensions = { columns = 120, lines = 40 }
option_as_alt = "Both"

[cursor.style]
shape = "Underline"
blinking = "Always"

[scrolling]
history = 50000
multiplier = 4

[selection]
save_to_clipboard = true

[terminal.shell]
program = "/bin/zsh"
args = ["-l"]

[env]
"MY.DOT.KEY" = "dotted"
"BAD=KEY" = "rejected"

[[keyboard.bindings]]
key = "T"
mods = "Command"
action = "CreateNewTab"

[[keyboard.bindings]]
key = "Plus"
mods = "Command"
action = "IncreaseFontSize"

[[keyboard.bindings]]
key = "J"
mods = "None"
mode = "Vi"
action = "SearchForward"
"##,
    )
    .unwrap();

    let report = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Alacritty,
            path: Some(src),
            output: Some(out.clone()),
            apply: true,
            dry_run: false,
            overwrite: false,
        },
        None,
        None,
    )
    .unwrap();

    let cfg = parse_clean(&out);
    assert_eq!(cfg.font.family, "Berkeley Mono");
    assert_eq!(cfg.font.size, 13.5);
    assert_eq!(cfg.font.letter_spacing, 1.0);
    assert_eq!(cfg.colors.foreground.as_deref(), Some("#d8dee9"));
    assert_eq!(cfg.colors.palette.len(), 16);
    assert_eq!(cfg.window.columns, 120);
    assert_eq!(cfg.window.rows, 40);
    assert_eq!(cfg.window.option_as_alt, thurm_config::OptionAsAlt::Both);
    assert_eq!(cfg.cursor.style, thurm_config::CursorStyle::Underline);
    assert!(cfg.cursor.blink);
    assert_eq!(cfg.terminal.scrollback, 50000);
    assert_eq!(cfg.terminal.scroll_multiplier, 4.0);
    assert!(cfg.terminal.copy_on_select);
    assert_eq!(
        cfg.terminal.env.get("MY.DOT.KEY").map(String::as_str),
        Some("dotted")
    );
    assert!(!cfg.terminal.env.contains_key("BAD=KEY"));
    assert_eq!(
        cfg.keybindings.get("cmd+t").map(String::as_str),
        Some("new_tab")
    );
    assert_eq!(
        cfg.keybindings.get("cmd+plus").map(String::as_str),
        Some("increase_font_size")
    );
    // Selection CellForeground/CellBackground should NOT emit warnings; modal Vi binding should.
    assert!(!report.warnings.iter().any(|w| w.contains("Cell")));
    assert!(report.warnings.iter().any(|w| w.contains("mode=\"Vi\"")));
}

#[test]
fn kitty_fixture_parses_and_maps_cleanly() {
    let dir = TempDir::new("kitty");
    let src = dir.join("kitty.conf");
    let out = dir.join("config.toml");

    std::fs::write(
        &src,
        r##"
# comment ending in backslash must NOT swallow next line \
kitty_mod ctrl+alt
font_family      Fira Code
font_size        14.0
disable_ligatures always
foreground       #c0caf5
background       #1a1b26
cursor           #c0caf5
selection_foreground #1a1b26
selection_background #33467c
color0 #15161e
color2 #9ece6a
background_opacity 0.95
window_padding_width 6 10
macos_option_as_alt yes
cursor_shape beam
cursor_blink_interval 0
scrollback_lines 20000
copy_on_select yes
map kitty_mod+t new_tab
map cmd+d launch --location=vsplit
map cmd+shift+d launch --location=hsplit
map alt+left neighboring_window left
"##,
    )
    .unwrap();

    execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Auto,
            path: Some(src),
            output: Some(out.clone()),
            apply: true,
            dry_run: false,
            overwrite: false,
        },
        None,
        None,
    )
    .unwrap();

    let cfg = parse_clean(&out);
    assert_eq!(cfg.font.family, "Fira Code");
    assert!(!cfg.font.ligatures);
    assert_eq!(cfg.window.padding_x, 10.0);
    assert_eq!(cfg.window.padding_y, 6.0);
    assert_eq!(cfg.window.option_as_alt, thurm_config::OptionAsAlt::Both);
    assert_eq!(cfg.cursor.style, thurm_config::CursorStyle::Beam);
    assert!(!cfg.cursor.blink);
    assert_eq!(cfg.terminal.scrollback, 20000);
    assert!(cfg.terminal.copy_on_select);
    // Sparse palette: index 0 and 2 set, gap at 1 is "", no trailing padding.
    assert_eq!(cfg.colors.palette, vec!["#15161e", "", "#9ece6a"]);
    let resolved_dark = cfg.theme_for(true);
    let default_dark = thurm_config::Config::default().theme_for(true);
    assert_eq!(resolved_dark.palette[0], 0x15161e);
    assert_eq!(resolved_dark.palette[1], default_dark.palette[1]);
    assert_eq!(resolved_dark.palette[2], 0x9ece6a);
    assert_eq!(
        cfg.keybindings.get("ctrl+alt+t").map(String::as_str),
        Some("new_tab")
    );
    assert_eq!(
        cfg.keybindings.get("cmd+d").map(String::as_str),
        Some("split_right")
    );
    assert_eq!(
        cfg.keybindings.get("cmd+shift+d").map(String::as_str),
        Some("split_down")
    );
    assert_eq!(
        cfg.keybindings.get("alt+left").map(String::as_str),
        Some("focus_left")
    );
}

#[test]
fn tmux_fixture_parses_options_root_binds_and_prefix_warnings() {
    let dir = TempDir::new("tmux");
    let src = dir.join(".tmux.conf");
    let out = dir.join("config.toml");

    std::fs::write(
        &src,
        r##"
set -g prefix C-a
set -g history-limit 100000
set -g default-shell "/opt/homebrew/bin/zsh"
set -g default-terminal "tmux-256color"
set -g mouse on
set -s set-clipboard external

bind | split-window -hc "#{pane_current_path}"
bind - split-window -c "/tmp/foo-h"
bind c new-window
bind x kill-pane
bind -r H resize-pane -L 5
bind n next-window
bind p previous-window
bind [ copy-mode
bind -n M-Left select-pane -L
bind -n M-Right select-pane -R
bind -n C-S-d split-window -v
bind -n ^A new-window
"##,
    )
    .unwrap();

    let report = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Auto,
            path: Some(src),
            output: Some(out.clone()),
            apply: true,
            dry_run: false,
            overwrite: false,
        },
        None,
        None,
    )
    .unwrap();

    let cfg = parse_clean(&out);
    assert_eq!(cfg.terminal.scrollback, 100_000);
    assert_eq!(
        cfg.terminal.shell.as_deref(),
        Some(["/opt/homebrew/bin/zsh".to_owned()].as_slice())
    );
    assert_eq!(cfg.terminal.term, "tmux-256color");
    assert_eq!(cfg.terminal.osc52, thurm_config::Osc52Mode::Copy);
    assert_eq!(
        cfg.keybindings.get("alt+left").map(String::as_str),
        Some("focus_left")
    );
    assert_eq!(
        cfg.keybindings.get("alt+right").map(String::as_str),
        Some("focus_right")
    );
    assert_eq!(
        cfg.keybindings.get("ctrl+shift+d").map(String::as_str),
        Some("split_down")
    );
    // `^A` normalizes to `ctrl+a`, NOT `ctrl+shift+a`.
    assert_eq!(
        cfg.keybindings.get("ctrl+a").map(String::as_str),
        Some("new_tab")
    );
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("prefix binding `C-a |` -> split_right"))
    );
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("prefix binding `C-a -` -> split_down"))
    );
    assert!(report.warnings.iter().any(|w| w.contains("copy-mode")));
}

#[test]
fn wezterm_static_parser_never_executes_lua_and_handles_edge_cases() {
    let dir = TempDir::new("wezterm");
    let src = dir.join(".wezterm.lua");
    let out = dir.join("config.toml");
    let canary = dir.join("pwned");

    std::fs::write(
        &src,
        format!(
            r#"
local wezterm = require 'wezterm'
local act = wezterm.action
os.execute("touch {}") -- must never execute!
--[=[
  Nested long comment with ]] inside!
  config.font_size = 99
]=]
local myreturn = function() end
myreturn {{ font_size = 88 }}
wezterm.font = "MustNotMatchAsEzterm"
local config = wezterm.config_builder()
config.font = wezterm.font_with_fallback({{ "Iosevka Term"; "Apple Color Emoji\é" }})
config.font_size = 14.5
config.color_scheme = "Tokyo Night"
config.term = "foo" .. "bar"
config.window_background_opacity = 0.9
config.default_cursor_style = "BlinkingBar"
config.scrollback_lines = 15000
config.window_padding = {{ left = 10; right = 14; top = 8; bottom = 8 }}
config.send_composed_key_when_left_alt_is_pressed = false
config.send_composed_key_when_right_alt_is_pressed = true
config.keys = {{
  {{ key = "d", mods = "CMD", action = act.SplitHorizontal {{ domain = "CurrentPaneDomain" }} }};
  {{ key = "d", mods = "CMD|SHIFT", action = wezterm.action.SplitVertical {{}} }};
  {{ key = "LeftArrow", mods = "ALT", action = act.ActivatePaneDirection("Left") }};
  {{ key = "s", mods = "CMD", action = act.SendString("Search") }};
  {{ key = "c", mods = "LEADER", action = act.SpawnTab("CurrentPaneDomain") }};
}}
return config
"#,
            canary.display()
        ),
    )
    .unwrap();

    let report = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Auto,
            path: Some(src),
            output: Some(out.clone()),
            apply: true,
            dry_run: false,
            overwrite: false,
        },
        None,
        None,
    )
    .unwrap();

    assert!(!canary.exists(), "Lua code must never execute");

    let cfg = parse_clean(&out);
    assert_eq!(cfg.font.family, "Iosevka Term");
    assert_eq!(cfg.font.fallback, vec!["Apple Color Emojié"]);
    assert_eq!(cfg.font.size, 14.5);
    assert_eq!(cfg.colors.theme.as_deref(), Some("tokyo-night"));
    // String concatenation `"foo" .. "bar"` is rejected rather than saved literally.
    assert_eq!(cfg.terminal.term, "xterm-256color");
    assert_eq!(cfg.window.opacity, 0.9);
    assert_eq!(cfg.window.padding_x, 12.0);
    assert_eq!(cfg.window.padding_y, 8.0);
    assert_eq!(cfg.window.option_as_alt, thurm_config::OptionAsAlt::Left);
    assert_eq!(cfg.cursor.style, thurm_config::CursorStyle::Beam);
    assert!(cfg.cursor.blink);
    assert_eq!(cfg.terminal.scrollback, 15000);
    assert_eq!(
        cfg.keybindings.get("cmd+d").map(String::as_str),
        Some("split_right")
    );
    assert_eq!(
        cfg.keybindings.get("cmd+shift+d").map(String::as_str),
        Some("split_down")
    );
    assert_eq!(
        cfg.keybindings.get("alt+left").map(String::as_str),
        Some("focus_left")
    );
    // `act.SendString("Search")` must NOT match `Search` -> `find`!
    assert!(!cfg.keybindings.contains_key("cmd+s"));
    assert!(report.warnings.iter().any(|w| w.contains("LEADER")));
}

#[test]
fn iterm2_xml_plist_dynamic_json_binary_plist_and_entity_perf() {
    let dir = TempDir::new("iterm2");
    let xml_path = dir.join("com.googlecode.iterm2.plist");
    let out_xml = dir.join("xml_config.toml");

    std::fs::write(
        &xml_path,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Default Bookmark Guid</key>
  <string>GUID-DEFAULT</string>
  <key>New Bookmarks</key>
  <array>
    <dict>
      <key>Guid</key>
      <string>GUID-OTHER</string>
      <key>Normal Font</key>
      <string>Courier 10</string>
    </dict>
    <dict>
      <key>Guid</key>
      <string>GUID-DEFAULT</string>
      <key>Normal Font</key>
      <string>JetBrainsMono-Regular 15</string>
      <key>ASCII Ligatures</key>
      <true/>
      <key>Background Color</key>
      <dict>
        <key>Red Component</key><real>0.1</real>
        <key>Green Component</key><real>0.2</real>
        <key>Blue Component</key><real>0.3</real>
      </dict>
      <key>Foreground Color</key>
      <dict>
        <key>Red Component</key><real>1.0</real>
        <key>Green Component</key><real>1.0</real>
        <key>Blue Component</key><real>1.0</real>
      </dict>
      <key>Ansi 0 Color</key>
      <dict>
        <key>Red Component</key><real>0.0</real>
        <key>Green Component</key><real>0.0</real>
        <key>Blue Component</key><real>0.0</real>
      </dict>
      <key>Transparency</key>
      <real>0.15</real>
      <key>Blur</key>
      <true/>
      <key>Blur Radius</key>
      <real>12.0</real>
      <key>Unlimited Scrollback</key>
      <false/>
      <key>Scrollback Lines</key>
      <integer>30000</integer>
      <key>Cursor Type</key>
      <integer>1</integer>
      <key>Blinking Cursor</key>
      <true/>
      <key>Option Key Sends</key>
      <integer>2</integer>
      <key>Right Option Key Sends</key>
      <integer>0</integer>
      <key>Custom Command</key>
      <string>Yes</string>
      <key>Command</key>
      <string>/bin/zsh -l -c 'café \é &amp; ok'</string>
    </dict>
  </array>
</dict>
</plist>"#,
    )
    .unwrap();

    execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Iterm2,
            path: Some(xml_path),
            output: Some(out_xml.clone()),
            apply: true,
            dry_run: false,
            overwrite: false,
        },
        None,
        None,
    )
    .unwrap();

    let cfg = parse_clean(&out_xml);
    assert_eq!(cfg.font.family, "JetBrainsMono");
    assert_eq!(cfg.font.size, 15.0);
    assert!(cfg.font.ligatures);
    assert_eq!(cfg.colors.background.as_deref(), Some("#1a334d"));
    assert_eq!(cfg.colors.foreground.as_deref(), Some("#ffffff"));
    assert_eq!(cfg.window.opacity, 0.85);
    assert_eq!(cfg.window.blur, 12);
    assert_eq!(cfg.terminal.scrollback, 30000);
    assert_eq!(cfg.cursor.style, thurm_config::CursorStyle::Beam);
    assert!(cfg.cursor.blink);
    assert_eq!(cfg.window.option_as_alt, thurm_config::OptionAsAlt::Left);
    assert_eq!(
        cfg.terminal.shell.as_deref(),
        Some(
            [
                "/bin/zsh".to_owned(),
                "-l".to_owned(),
                "-c".to_owned(),
                "café \\é & ok".to_owned()
            ]
            .as_slice()
        )
    );

    // Binary plist emits quoted path and ~/iterm2.xml.plist guidance without failing harshly.
    let bin_path = dir.join("my iterm's.plist");
    std::fs::write(&bin_path, b"bplist00\x00\x01\x02").unwrap();
    let bin_report = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Iterm2,
            path: Some(bin_path),
            output: Some(dir.join("unused.toml")),
            apply: true,
            dry_run: false,
            overwrite: false,
        },
        None,
        None,
    )
    .unwrap();
    assert!(!bin_report.applied);
    assert!(bin_report.warnings.iter().any(|w| {
        w.contains("plutil -convert xml1 -o ~/iterm2.xml.plist '")
            && w.contains("my iterm'\\''s.plist")
    }));

    // Dynamic Profiles: >16 files sorted deterministically before truncating.
    let home_dir = dir.join("home");
    let dyn_dir = home_dir.join("Library/Application Support/iTerm2/DynamicProfiles");
    std::fs::create_dir_all(&dyn_dir).unwrap();
    for idx in 0..20u8 {
        let p = dyn_dir.join(format!("{idx:02}.json"));
        let size = 10 + idx;
        std::fs::write(
            &p,
            format!(r#"{{"Profiles": [{{"Normal Font": "Menlo-Regular {size}"}}]}}"#),
        )
        .unwrap();
    }
    let dyn_out = dir.join("dyn_config.toml");
    let dyn_report = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Iterm2,
            path: None,
            output: Some(dyn_out.clone()),
            apply: true,
            dry_run: false,
            overwrite: false,
        },
        Some(&home_dir),
        None,
    )
    .unwrap();
    assert_eq!(dyn_report.sources.len(), 16);
    assert!(dyn_report.sources[0].path.ends_with("00.json"));
    assert!(dyn_report.sources[15].path.ends_with("15.json"));
    let dyn_cfg = parse_clean(&dyn_out);
    assert_eq!(dyn_cfg.font.family, "Menlo");
    assert_eq!(dyn_cfg.font.size, 10.0);

    // 100k `&` chars in XML plist must run linearly without O(N^2) hang.
    let many_amps = format!(
        "<plist version=\"1.0\"><dict><key>Terminal Type</key><string>{}&amp;</string></dict></plist>",
        "&".repeat(100_000)
    );
    let start = std::time::Instant::now();
    let parsed_amps = parsers::parse_source(Tool::ITerm2, many_amps.as_bytes(), None).unwrap();
    assert!(
        start.elapsed() < std::time::Duration::from_secs(1),
        "XML entity decoding took {:?}",
        start.elapsed()
    );
    assert_eq!(
        parsed_amps
            .settings
            .get("terminal.term")
            .and_then(|v| v.as_str())
            .map(str::len),
        Some(100_001)
    );
}

#[test]
fn zellij_kdl_fixture_parses_settings_kdl_v2_slashdash_and_utf8_escapes() {
    let dir = TempDir::new("zellij");
    let src = dir.join("config.kdl");
    let out = dir.join("config.toml");

    std::fs::write(
        &src,
        r#"
// Zellij configuration
theme "gruvbox-dark"
scroll_buffer_size 40000
copy_on_select #true
default_shell "/bin/fish"
pane_frames #false
/- theme "dracula"
/- {
    scroll_buffer_size 1
}

/* Nested /* block comment */ handled cleanly */
keybinds {
    shared_except "locked" {
        bind "Ctrl t" { NewTab; }
        bind "Alt +" { /- NewPane "Down"; NewPane "Right"; }
        bind "Alt |" { NewPane "Down"; }
        bind "Ctrl w" { CloseFocus; }
        bind "Alt Left" { MoveFocus "Left"; }
        bind "Alt f" { ToggleFocusFullscreen; }
    }
    shared_except "normal" {
        bind "Alt x" { CloseTab; }
    }
    shared_among "normal" {
        bind "Alt ]" { GoToNextTab; }
    }
    pane {
        bind "n" { NewPane "Right"; }
    }
}
"#,
    )
    .unwrap();

    let report = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Auto,
            path: Some(src),
            output: Some(out.clone()),
            apply: true,
            dry_run: false,
            overwrite: false,
        },
        None,
        None,
    )
    .unwrap();

    let cfg = parse_clean(&out);
    assert_eq!(cfg.colors.theme.as_deref(), Some("gruvbox-dark"));
    assert_eq!(cfg.terminal.scrollback, 40000);
    assert!(cfg.terminal.copy_on_select);
    assert_eq!(
        cfg.terminal.shell.as_deref(),
        Some(["/bin/fish".to_owned()].as_slice())
    );
    assert_eq!(cfg.window.pane_headers, thurm_config::PaneHeadersMode::Hidden);
    assert_eq!(
        cfg.keybindings.get("ctrl+t").map(String::as_str),
        Some("new_tab")
    );
    assert_eq!(
        cfg.keybindings.get("alt+plus").map(String::as_str),
        Some("split_right")
    );
    assert_eq!(
        cfg.keybindings.get("alt+|").map(String::as_str),
        Some("split_down")
    );
    assert_eq!(
        cfg.keybindings.get("ctrl+w").map(String::as_str),
        Some("close_pane")
    );
    assert_eq!(
        cfg.keybindings.get("alt+left").map(String::as_str),
        Some("focus_left")
    );
    assert_eq!(
        cfg.keybindings.get("alt+f").map(String::as_str),
        Some("zoom_split")
    );
    assert_eq!(
        cfg.keybindings.get("alt+right_bracket").map(String::as_str),
        Some("next_tab")
    );
    // `shared_except "normal"` must NOT be treated as a direct mode!
    assert!(!cfg.keybindings.contains_key("alt+x"));
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("modal binding `shared_except`"))
    );
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("modal binding `pane`"))
    );

    // Multi-byte UTF-8 after `\` in KDL string must never panic.
    let utf8_kdl = "default_shell \"/bin/\\é\"\n";
    let parsed = parsers::parse_source(Tool::Zellij, utf8_kdl.as_bytes(), None).unwrap();
    assert_eq!(
        parsed
            .settings
            .get("terminal.shell")
            .and_then(|v| v.as_array())
            .unwrap()[0]
            .as_str(),
        Some("/bin/é")
    );
}

#[test]
fn dry_run_preserves_disk_and_overwrite_resolves_conflicts_keeping_comments() {
    let dir = TempDir::new("conflicts");
    let src = dir.join("ghostty.conf");
    let out = dir.join("config.toml");

    std::fs::write(
        &src,
        "font-family = \"TX-02\"\nfont-size = 14\nkeybind = cmd+d=new_split:right\nkeybind = cmd+t=new_tab\nkeybind = cmd+>=next_tab\n",
    )
    .unwrap();

    let existing = r#"# User's custom header comment
[font]
# Keep this font comment
size = 18.0 # inline comment

[keybindings]
"cmd+d" = "split_down" # keep my custom binding
"#;
    std::fs::write(&out, existing).unwrap();

    // 1. Dry-run preview must not modify file.
    let dry = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Ghostty,
            path: Some(src.clone()),
            output: Some(out.clone()),
            apply: false,
            dry_run: true,
            overwrite: false,
        },
        None,
        None,
    )
    .unwrap();
    assert!(dry.dry_run);
    assert!(!dry.applied);
    assert_eq!(std::fs::read_to_string(&out).unwrap(), existing);
    assert_eq!(dry.conflicts.len(), 2);
    assert!(
        dry.conflicts
            .iter()
            .all(|c| c.resolution == "kept_existing")
    );

    // 1b. Dry-run + --overwrite sets `would_overwrite` without touching disk.
    let dry_overwrite = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Ghostty,
            path: Some(src.clone()),
            output: Some(out.clone()),
            apply: false,
            dry_run: true,
            overwrite: true,
        },
        None,
        None,
    )
    .unwrap();
    assert!(!dry_overwrite.applied);
    assert_eq!(std::fs::read_to_string(&out).unwrap(), existing);
    assert_eq!(dry_overwrite.conflicts.len(), 2);
    assert!(
        dry_overwrite
            .conflicts
            .iter()
            .all(|c| c.resolution == "would_overwrite")
    );

    // 2. Apply without --overwrite keeps conflicts and preserves comments.
    let applied = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Ghostty,
            path: Some(src.clone()),
            output: Some(out.clone()),
            apply: true,
            dry_run: false,
            overwrite: false,
        },
        None,
        None,
    )
    .unwrap();
    assert!(applied.applied);
    let after_keep = std::fs::read_to_string(&out).unwrap();
    assert!(after_keep.contains("# User's custom header comment"));
    assert!(after_keep.contains("# Keep this font comment"));
    assert!(after_keep.contains("# inline comment"));
    assert!(after_keep.contains("# keep my custom binding"));
    let cfg = parse_clean(&out);
    assert_eq!(cfg.font.family, "TX-02");
    assert_eq!(cfg.font.size, 18.0);
    assert_eq!(
        cfg.keybindings.get("cmd+d").map(String::as_str),
        Some("split_down")
    );
    assert_eq!(
        cfg.keybindings.get("cmd+t").map(String::as_str),
        Some("new_tab")
    );
    assert_eq!(
        cfg.keybindings.get("cmd+>").map(String::as_str),
        Some("next_tab")
    );

    // 3. Apply with --overwrite replaces conflicts while still preserving comments.
    let overwritten = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Ghostty,
            path: Some(src),
            output: Some(out.clone()),
            apply: true,
            dry_run: false,
            overwrite: true,
        },
        None,
        None,
    )
    .unwrap();
    assert!(overwritten.applied);
    assert_eq!(overwritten.conflicts.len(), 2);
    assert!(
        overwritten
            .conflicts
            .iter()
            .all(|c| c.resolution == "overwritten")
    );
    let after_overwrite = std::fs::read_to_string(&out).unwrap();
    assert!(after_overwrite.contains("# Keep this font comment"));
    assert!(after_overwrite.contains("# inline comment"));
    assert!(after_overwrite.contains("# keep my custom binding"));
    let cfg2 = parse_clean(&out);
    assert_eq!(cfg2.font.size, 14.0);
    assert_eq!(
        cfg2.keybindings.get("cmd+d").map(String::as_str),
        Some("split_right")
    );
}

#[test]
fn rejects_oversized_malformed_nonregular_and_allows_symlinked_source_dotfiles() {
    let dir = TempDir::new("safety");
    let out = dir.join("config.toml");

    // 1. Oversized (> 256 KiB)
    let big = dir.join("kitty.conf");
    let payload = "font_size 14\n".repeat((MAX_CONFIG_BYTES / 10) + 100);
    std::fs::write(&big, payload).unwrap();
    let err = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Kitty,
            path: Some(big),
            output: Some(out.clone()),
            apply: false,
            dry_run: true,
            overwrite: false,
        },
        None,
        None,
    )
    .unwrap_err();
    assert!(err.contains("256 KiB"), "unexpected error: {err}");

    // 2. Malformed inputs
    let bad_toml = dir.join("alacritty.toml");
    std::fs::write(&bad_toml, "[font\nsize = ").unwrap();
    assert!(
        execute_migration_with_dirs(
            &MigrateArgs {
                from: FromTool::Alacritty,
                path: Some(bad_toml),
                output: Some(out.clone()),
                apply: false,
                dry_run: true,
                overwrite: false,
            },
            None,
            None,
        )
        .is_err()
    );

    let bad_kdl = dir.join("config.kdl");
    std::fs::write(&bad_kdl, "keybinds { shared { ").unwrap();
    assert!(
        execute_migration_with_dirs(
            &MigrateArgs {
                from: FromTool::Zellij,
                path: Some(bad_kdl),
                output: Some(out.clone()),
                apply: false,
                dry_run: true,
                overwrite: false,
            },
            None,
            None,
        )
        .is_err()
    );

    let bad_plist = dir.join("com.googlecode.iterm2.plist");
    std::fs::write(&bad_plist, "<plist><dict><key>x</key>").unwrap();
    assert!(
        execute_migration_with_dirs(
            &MigrateArgs {
                from: FromTool::Iterm2,
                path: Some(bad_plist),
                output: Some(out.clone()),
                apply: false,
                dry_run: true,
                overwrite: false,
            },
            None,
            None,
        )
        .is_err()
    );

    // 3. Symlinked source dotfile pointing to a regular file succeeds (Nix/Home Manager/Stow).
    let real_src = dir.join("real.conf");
    std::fs::write(&real_src, "font_size 14\n").unwrap();
    let link_src = dir.join("kitty_link.conf");
    std::os::unix::fs::symlink(&real_src, &link_src).unwrap();
    let sym_ok = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Kitty,
            path: Some(link_src),
            output: Some(out.clone()),
            apply: false,
            dry_run: true,
            overwrite: false,
        },
        None,
        None,
    )
    .unwrap();
    assert_eq!(sym_ok.settings.len(), 1);

    // 4. Directory and symlink-to-dir rejected.
    let sub = dir.join("subdir");
    std::fs::create_dir(&sub).unwrap();
    let link_dir = dir.join("link_dir.conf");
    std::os::unix::fs::symlink(&sub, &link_dir).unwrap();
    for p in [sub, link_dir] {
        assert!(
            execute_migration_with_dirs(
                &MigrateArgs {
                    from: FromTool::Kitty,
                    path: Some(p),
                    output: Some(out.clone()),
                    apply: false,
                    dry_run: true,
                    overwrite: false,
                },
                None,
                None,
            )
            .is_err()
        );
    }

    // 5. FIFO and symlink-to-FIFO rejected without hanging.
    let fifo = dir.join("fifo.conf");
    let c_fifo = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
    assert_eq!(rc, 0);
    let link_fifo = dir.join("link_fifo.conf");
    std::os::unix::fs::symlink(&fifo, &link_fifo).unwrap();
    for p in [fifo, link_fifo] {
        let fifo_err = execute_migration_with_dirs(
            &MigrateArgs {
                from: FromTool::Kitty,
                path: Some(p),
                output: Some(out.clone()),
                apply: false,
                dry_run: true,
                overwrite: false,
            },
            None,
            None,
        )
        .unwrap_err();
        assert!(
            fifo_err.contains("not a regular file"),
            "unexpected error: {fifo_err}"
        );
    }

    // 6. Target symlink refused (`O_NOFOLLOW` strictly enforced on output).
    let real_out = dir.join("real_out.toml");
    std::fs::write(&real_out, "[font]\nsize = 12.0\n").unwrap();
    let link_out = dir.join("link_out.toml");
    std::os::unix::fs::symlink(&real_out, &link_out).unwrap();
    assert!(
        execute_migration_with_dirs(
            &MigrateArgs {
                from: FromTool::Kitty,
                path: Some(real_src.clone()),
                output: Some(link_out),
                apply: true,
                dry_run: false,
                overwrite: false,
            },
            None,
            None,
        )
        .is_err()
    );
    assert_eq!(
        std::fs::read_to_string(&real_out).unwrap(),
        "[font]\nsize = 12.0\n"
    );

    // 7. Empty `--output ""` rejected upfront.
    assert!(
        execute_migration_with_dirs(
            &MigrateArgs {
                from: FromTool::Kitty,
                path: Some(real_src),
                output: Some(PathBuf::new()),
                apply: false,
                dry_run: true,
                overwrite: false,
            },
            None,
            None,
        )
        .is_err()
    );
}

#[test]
fn out_of_bounds_values_are_skipped_and_output_stays_valid_config() {
    let dir = TempDir::new("bounds");
    let src = dir.join("ghostty.conf");
    let out = dir.join("config.toml");

    std::fs::write(
        &src,
        "font-size = 9999\nscrollback-limit = -1\nbackground-opacity = 5.0\nbackground = not-a-color\ntheme = nonexistent-theme-xyz\nfont-family = Menlo\n",
    )
    .unwrap();

    let report = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Ghostty,
            path: Some(src),
            output: Some(out.clone()),
            apply: true,
            dry_run: false,
            overwrite: false,
        },
        None,
        None,
    )
    .unwrap();

    assert!(report.applied);
    assert!(report.warnings.len() >= 5);
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("negative scrollback-limit"))
    );
    let cfg = parse_clean(&out);
    assert_eq!(cfg.font.family, "Menlo");
    assert_eq!(cfg.font.size, 16.0);
    assert_eq!(cfg.terminal.scrollback, 10_000);
}

#[test]
fn json_report_and_cli_flags_work() {
    let dir = TempDir::new("json");
    let src = dir.join("kitty.conf");
    let out = dir.join("config.toml");
    std::fs::write(&src, "font_size 17\nmap cmd+t new_tab\n").unwrap();

    let report = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Auto,
            path: Some(src.clone()),
            output: Some(out.clone()),
            apply: false,
            dry_run: false,
            overwrite: false,
        },
        None,
        None,
    )
    .unwrap();

    let val: serde_json::Value = serde_json::to_value(&report).unwrap();
    assert_eq!(val["applied"], false);
    assert_eq!(val["dry_run"], true);
    assert_eq!(val["overwrite"], false);
    assert_eq!(val["sources"][0]["tool"], "kitty");
    assert_eq!(val["settings"][0]["key"], "font.size");
    assert_eq!(val["keybindings"][0]["chord"], "cmd+t");
    assert_eq!(val["keybindings"][0]["action"], "new_tab");
    assert!(val["conflicts"].is_array());
    assert!(val["warnings"].is_array());

    assert!(Cli::try_parse_from(["thurm", "migrate"]).is_ok());
    assert!(
        Cli::try_parse_from([
            "thurm",
            "--json",
            "migrate",
            "--from",
            "ghostty",
            "--path",
            src.to_str().unwrap(),
            "--output",
            out.to_str().unwrap(),
            "--apply",
            "--overwrite",
        ])
        .is_ok()
    );
    assert!(
        Cli::try_parse_from(["thurm", "migrate", "--apply", "--dry-run"]).is_err(),
        "--apply and --dry-run must conflict"
    );
}

#[test]
fn auto_scan_detects_multiple_tools_without_env_mutation() {
    let dir = TempDir::new("autoscan");
    let home = dir.join("home");
    let xdg = dir.join("xdg");
    let ghostty_dir = xdg.join("ghostty");
    let zellij_dir = xdg.join("zellij");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ghostty_dir).unwrap();
    std::fs::create_dir_all(&zellij_dir).unwrap();
    std::fs::write(
        ghostty_dir.join("config"),
        "theme = nord\nscrollback-limit = 1200000\n",
    )
    .unwrap();
    std::fs::write(
        zellij_dir.join("config.kdl"),
        "theme \"dracula\"\nscroll_buffer_size 50000\n",
    )
    .unwrap();

    let out = dir.join("config.toml");
    let report = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Auto,
            path: None,
            output: Some(out.clone()),
            apply: true,
            dry_run: false,
            overwrite: false,
        },
        Some(&home),
        Some(&xdg),
    )
    .unwrap();

    assert!(report.applied);
    assert!(report.sources.iter().any(|s| s.tool == Tool::Ghostty));
    assert!(report.sources.iter().any(|s| s.tool == Tool::Zellij));
    assert!(report.conflicts.iter().any(|c| {
        c.kind == "source" && c.key == "colors.theme" && c.resolution == "skipped_source"
    }));
    let cfg = parse_clean(&out);
    assert_eq!(cfg.colors.theme.as_deref(), Some("nord"));
    assert_eq!(cfg.terminal.scrollback, 12000);
}

#[test]
fn wezterm_unclosed_long_string_utf8_and_paren_adjust_pane_size() {
    let dir = TempDir::new("wezterm-long");
    let src1 = dir.join("unclosed_utf8.lua");
    std::fs::write(&src1, "config.term = [[éa").unwrap();
    let out1 = dir.join("out1.toml");
    let r1 = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Wezterm,
            path: Some(src1),
            output: Some(out1),
            apply: false,
            dry_run: true,
            overwrite: false,
        },
        None,
        None,
    )
    .unwrap();
    assert!(!r1.settings.iter().any(|s| s.key == "terminal.term"));

    let src2 = dir.join("unclosed_ascii.lua");
    std::fs::write(&src2, "config.term = [[hello").unwrap();
    let out2 = dir.join("out2.toml");
    let r2 = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Wezterm,
            path: Some(src2),
            output: Some(out2),
            apply: false,
            dry_run: true,
            overwrite: false,
        },
        None,
        None,
    )
    .unwrap();
    assert!(!r2.settings.iter().any(|s| s.key == "terminal.term"));

    let src3 = dir.join("adjust.lua");
    std::fs::write(
        &src3,
        "config.keys = { { key = 'h', mods = 'CMD|SHIFT', action = act.AdjustPaneSize({ 'Left', 5 }) } }\n",
    )
    .unwrap();
    let out3 = dir.join("out3.toml");
    let r3 = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Wezterm,
            path: Some(src3),
            output: Some(out3),
            apply: false,
            dry_run: true,
            overwrite: false,
        },
        None,
        None,
    )
    .unwrap();
    assert!(
        r3.keybindings
            .iter()
            .any(|k| k.chord == "cmd+shift+h" && k.action == "resize_left")
    );
}

#[test]
fn kritika_regressions_ghostty_scrollback_alacritty_osc52_and_kitty_continuations() {
    let dir = TempDir::new("kritika-reg");

    // 1. Ghostty byte-sized scrollback (> 100_000 bytes) is converted to approx lines + warned.
    let g_src = dir.join("ghostty.conf");
    std::fs::write(&g_src, "scrollback-limit = 10000000\n").unwrap();
    let g_out = dir.join("g.toml");
    let gr = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Ghostty,
            path: Some(g_src),
            output: Some(g_out.clone()),
            apply: true,
            dry_run: false,
            overwrite: false,
        },
        None,
        None,
    )
    .unwrap();
    assert!(gr.warnings.iter().any(|w| w.contains("bytes")));
    assert_eq!(parse_clean(&g_out).terminal.scrollback, 100_000);

    // 2. Alacritty unknown osc52 warns instead of silently dropping.
    let a_src = dir.join("alacritty.toml");
    std::fs::write(&a_src, "[terminal]\nosc52 = \"FutureMode\"\n").unwrap();
    let ar = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Alacritty,
            path: Some(a_src),
            output: Some(dir.join("a.toml")),
            apply: false,
            dry_run: true,
            overwrite: false,
        },
        None,
        None,
    )
    .unwrap();
    assert!(ar.warnings.iter().any(|w| w.contains("unknown osc52 mode")));

    // 3. Kitty leading-backslash continuations join cleanly; trailing backslashes do not.
    let k_src = dir.join("kitty.conf");
    std::fs::write(
        &k_src,
        "map cmd+t\n\\ new_tab\nfont_family Foo\\\nfont_size 15\n",
    )
    .unwrap();
    let kr = execute_migration_with_dirs(
        &MigrateArgs {
            from: FromTool::Kitty,
            path: Some(k_src),
            output: Some(dir.join("k.toml")),
            apply: false,
            dry_run: true,
            overwrite: false,
        },
        None,
        None,
    )
    .unwrap();
    assert!(
        kr.keybindings
            .iter()
            .any(|k| k.chord == "cmd+t" && k.action == "new_tab")
    );
    assert!(
        kr.settings
            .iter()
            .any(|s| s.key == "font.size" && s.value.as_f64() == Some(15.0))
    );
}
