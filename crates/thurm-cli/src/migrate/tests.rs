use super::*;
use crate::Cli;
use clap::Parser;
use std::os::unix::fs::PermissionsExt;

fn temp_dir(label: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("thurm-migrate-{label}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn ghostty_fixture_parses_and_maps_cleanly() {
    let dir = temp_dir("ghostty");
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
background-blur-radius = 20
window-padding-x = 12
window-padding-y = 10
macos-option-as-alt = left
cursor-style = bar
cursor-style-blink = true
scrollback-limit = 25000
copy-on-select = clipboard
command = /opt/homebrew/bin/fish -l
keybind = cmd+shift+d=new_split:down
keybind = cmd+d=new_split:right
keybind = super+shift+t=new_tab
keybind = ctrl+alt+left=goto_split:left
keybind = cmd+k=unbind
"##,
    )
    .unwrap();

    let report = execute_migration(&MigrateArgs {
        from: FromTool::Auto,
        path: Some(cfg_path),
        output: Some(out_path.clone()),
        apply: true,
        dry_run: false,
        overwrite: false,
    })
    .unwrap();

    assert!(report.applied);
    assert_eq!(report.sources.len(), 1);
    assert_eq!(report.sources[0].tool, Tool::Ghostty);

    let written = std::fs::read_to_string(&out_path).unwrap();
    let parsed = thurm_config::Config::parse(&written).unwrap();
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
    assert_eq!(parsed.colors.palette.len(), 16);
    assert_eq!(parsed.colors.palette[0], "#45475a");
    assert_eq!(parsed.colors.palette[1], "#f38ba8");
    assert!(parsed.colors.bold_is_bright);
    assert!((parsed.window.opacity - 0.92).abs() < 1e-6);
    assert_eq!(parsed.window.blur, 20);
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

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn alacritty_fixture_parses_and_maps_cleanly() {
    let dir = temp_dir("alacritty");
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

[[keyboard.bindings]]
key = "T"
mods = "Command"
action = "CreateNewTab"

[[keyboard.bindings]]
key = "Plus"
mods = "Command"
action = "IncreaseFontSize"
"##,
    )
    .unwrap();

    execute_migration(&MigrateArgs {
        from: FromTool::Alacritty,
        path: Some(src),
        output: Some(out.clone()),
        apply: true,
        dry_run: false,
        overwrite: false,
    })
    .unwrap();

    let cfg = thurm_config::Config::parse(&std::fs::read_to_string(&out).unwrap()).unwrap();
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
        cfg.keybindings.get("cmd+t").map(String::as_str),
        Some("new_tab")
    );
    assert_eq!(
        cfg.keybindings.get("cmd+plus").map(String::as_str),
        Some("increase_font_size")
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn kitty_fixture_parses_and_maps_cleanly() {
    let dir = temp_dir("kitty");
    let src = dir.join("kitty.conf");
    let out = dir.join("config.toml");

    std::fs::write(
        &src,
        r##"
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
color1 #f7768e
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

    execute_migration(&MigrateArgs {
        from: FromTool::Auto,
        path: Some(src),
        output: Some(out.clone()),
        apply: true,
        dry_run: false,
        overwrite: false,
    })
    .unwrap();

    let cfg = thurm_config::Config::parse(&std::fs::read_to_string(&out).unwrap()).unwrap();
    assert_eq!(cfg.font.family, "Fira Code");
    assert!(!cfg.font.ligatures);
    assert_eq!(cfg.window.padding_x, 10.0);
    assert_eq!(cfg.window.padding_y, 6.0);
    assert_eq!(cfg.window.option_as_alt, thurm_config::OptionAsAlt::Both);
    assert_eq!(cfg.cursor.style, thurm_config::CursorStyle::Beam);
    assert!(!cfg.cursor.blink);
    assert_eq!(cfg.terminal.scrollback, 20000);
    assert!(cfg.terminal.copy_on_select);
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

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn tmux_fixture_parses_options_root_binds_and_prefix_warnings() {
    let dir = temp_dir("tmux");
    let src = dir.join(".tmux.conf");
    let out = dir.join("config.toml");

    std::fs::write(
        &src,
        r#"
set -g prefix C-a
set -g history-limit 100000
set -g default-shell "/opt/homebrew/bin/zsh"
set -g default-terminal "tmux-256color"
set -g mouse on
set -s set-clipboard external

bind | split-window -h
bind - split-window -v
bind c new-window
bind x kill-pane
bind -r H resize-pane -L 5
bind n next-window
bind p previous-window
bind [ copy-mode
bind -n M-Left select-pane -L
bind -n M-Right select-pane -R
bind -n C-S-d split-window -v
"#,
    )
    .unwrap();

    let report = execute_migration(&MigrateArgs {
        from: FromTool::Auto,
        path: Some(src),
        output: Some(out.clone()),
        apply: true,
        dry_run: false,
        overwrite: false,
    })
    .unwrap();

    let cfg = thurm_config::Config::parse(&std::fs::read_to_string(&out).unwrap()).unwrap();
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
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("prefix binding `C-a |` -> split_right"))
    );
    assert!(report.warnings.iter().any(|w| w.contains("copy-mode")));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn wezterm_static_parser_never_executes_lua_and_maps_settings() {
    let dir = temp_dir("wezterm");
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
--[[
  config.font_size = 99
--]]
local config = wezterm.config_builder()
config.font = wezterm.font_with_fallback({{ "Iosevka Term", "Apple Color Emoji" }})
config.font_size = 14.5
config.color_scheme = "Tokyo Night"
config.window_background_opacity = 0.9
config.default_cursor_style = "BlinkingBar"
config.scrollback_lines = 15000
config.window_padding = {{ left = 10, right = 14, top = 8, bottom = 8 }}
config.send_composed_key_when_left_alt_is_pressed = false
config.send_composed_key_when_right_alt_is_pressed = true
config.keys = {{
  {{ key = "d", mods = "CMD", action = act.SplitHorizontal {{ domain = "CurrentPaneDomain" }} }},
  {{ key = "d", mods = "CMD|SHIFT", action = wezterm.action.SplitVertical {{}} }},
  {{ key = "LeftArrow", mods = "ALT", action = act.ActivatePaneDirection("Left") }},
  {{ key = "c", mods = "LEADER", action = act.SpawnTab("CurrentPaneDomain") }},
}}
return config
"#,
            canary.display()
        ),
    )
    .unwrap();

    let report = execute_migration(&MigrateArgs {
        from: FromTool::Auto,
        path: Some(src),
        output: Some(out.clone()),
        apply: true,
        dry_run: false,
        overwrite: false,
    })
    .unwrap();

    assert!(!canary.exists(), "Lua code must never execute");

    let cfg = thurm_config::Config::parse(&std::fs::read_to_string(&out).unwrap()).unwrap();
    assert_eq!(cfg.font.family, "Iosevka Term");
    assert_eq!(cfg.font.fallback, vec!["Apple Color Emoji"]);
    assert_eq!(cfg.font.size, 14.5);
    assert_eq!(cfg.colors.theme.as_deref(), Some("tokyo-night"));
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
    assert!(report.warnings.iter().any(|w| w.contains("LEADER")));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn iterm2_xml_plist_dynamic_json_and_binary_plist_warning() {
    let dir = temp_dir("iterm2");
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
    </dict>
  </array>
</dict>
</plist>"#,
    )
    .unwrap();

    execute_migration(&MigrateArgs {
        from: FromTool::Iterm2,
        path: Some(xml_path),
        output: Some(out_xml.clone()),
        apply: true,
        dry_run: false,
        overwrite: false,
    })
    .unwrap();

    let cfg = thurm_config::Config::parse(&std::fs::read_to_string(&out_xml).unwrap()).unwrap();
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

    // Binary plist emits a helpful warning and does not fail harshly.
    let bin_path = dir.join("binary.plist");
    std::fs::write(&bin_path, b"bplist00\x00\x01\x02").unwrap();
    let bin_report = execute_migration(&MigrateArgs {
        from: FromTool::Iterm2,
        path: Some(bin_path),
        output: Some(dir.join("unused.toml")),
        apply: true,
        dry_run: false,
        overwrite: false,
    })
    .unwrap();
    assert!(!bin_report.applied);
    assert!(
        bin_report
            .warnings
            .iter()
            .any(|w| w.contains("plutil -convert xml1"))
    );

    // Dynamic Profiles JSON
    let dyn_dir = dir.join("DynamicProfiles");
    std::fs::create_dir_all(&dyn_dir).unwrap();
    let json_path = dyn_dir.join("dev.json");
    std::fs::write(
        &json_path,
        r#"{
          "Profiles": [{
            "Name": "Dev",
            "Normal Font": "Menlo-Regular 13",
            "Scrollback Lines": 5000,
            "Unlimited Scrollback": true
          }]
        }"#,
    )
    .unwrap();
    let json_out = dir.join("json_config.toml");
    execute_migration(&MigrateArgs {
        from: FromTool::Auto,
        path: Some(json_path),
        output: Some(json_out.clone()),
        apply: true,
        dry_run: false,
        overwrite: false,
    })
    .unwrap();
    let dyn_cfg =
        thurm_config::Config::parse(&std::fs::read_to_string(&json_out).unwrap()).unwrap();
    assert_eq!(dyn_cfg.font.family, "Menlo");
    assert_eq!(dyn_cfg.font.size, 13.0);
    assert_eq!(dyn_cfg.terminal.scrollback, 10_000_000);

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn zellij_kdl_fixture_parses_settings_and_keybinds() {
    let dir = temp_dir("zellij");
    let src = dir.join("config.kdl");
    let out = dir.join("config.toml");

    std::fs::write(
        &src,
        r#"
// Zellij configuration
theme "gruvbox-dark"
scroll_buffer_size 40000
copy_on_select true
default_shell "/bin/fish"
pane_frames false

/* Nested /* block comment */ handled cleanly */
keybinds {
    shared_except "locked" {
        bind "Ctrl t" { NewTab; }
        bind "Alt n" { NewPane "Down"; }
        bind "Ctrl w" { CloseFocus; }
        bind "Alt Left" { MoveFocus "Left"; }
        bind "Alt f" { ToggleFocusFullscreen; }
    }
    pane {
        bind "n" { NewPane "Right"; }
    }
}
"#,
    )
    .unwrap();

    let report = execute_migration(&MigrateArgs {
        from: FromTool::Auto,
        path: Some(src),
        output: Some(out.clone()),
        apply: true,
        dry_run: false,
        overwrite: false,
    })
    .unwrap();

    let cfg = thurm_config::Config::parse(&std::fs::read_to_string(&out).unwrap()).unwrap();
    assert_eq!(cfg.colors.theme.as_deref(), Some("gruvbox-dark"));
    assert_eq!(cfg.terminal.scrollback, 40000);
    assert!(cfg.terminal.copy_on_select);
    assert_eq!(
        cfg.terminal.shell.as_deref(),
        Some(["/bin/fish".to_owned()].as_slice())
    );
    assert!(!cfg.window.pane_headers);
    assert_eq!(
        cfg.keybindings.get("ctrl+t").map(String::as_str),
        Some("new_tab")
    );
    assert_eq!(
        cfg.keybindings.get("alt+n").map(String::as_str),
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
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("modal binding `pane`"))
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn dry_run_preserves_disk_and_overwrite_resolves_conflicts_keeping_comments() {
    let dir = temp_dir("conflicts");
    let src = dir.join("ghostty.conf");
    let out = dir.join("config.toml");

    std::fs::write(
        &src,
        "font-family = \"TX-02\"\nfont-size = 14\nkeybind = cmd+d=split_right\nkeybind = cmd+t=new_tab\n",
    )
    .unwrap();
    // Wait: Ghostty uses new_split:right, so use valid Ghostty action!
    std::fs::write(
        &src,
        "font-family = \"TX-02\"\nfont-size = 14\nkeybind = cmd+d=new_split:right\nkeybind = cmd+t=new_tab\n",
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
    let dry = execute_migration(&MigrateArgs {
        from: FromTool::Ghostty,
        path: Some(src.clone()),
        output: Some(out.clone()),
        apply: false,
        dry_run: true,
        overwrite: false,
    })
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

    // 2. Apply without --overwrite keeps conflicts and preserves comments.
    let applied = execute_migration(&MigrateArgs {
        from: FromTool::Ghostty,
        path: Some(src.clone()),
        output: Some(out.clone()),
        apply: true,
        dry_run: false,
        overwrite: false,
    })
    .unwrap();
    assert!(applied.applied);
    let after_keep = std::fs::read_to_string(&out).unwrap();
    assert!(after_keep.contains("# User's custom header comment"));
    assert!(after_keep.contains("# Keep this font comment"));
    assert!(after_keep.contains("# inline comment"));
    assert!(after_keep.contains("# keep my custom binding"));
    let cfg = thurm_config::Config::parse(&after_keep).unwrap();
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

    // 3. Apply with --overwrite replaces conflicts while still preserving comments.
    let overwritten = execute_migration(&MigrateArgs {
        from: FromTool::Ghostty,
        path: Some(src),
        output: Some(out.clone()),
        apply: true,
        dry_run: false,
        overwrite: true,
    })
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
    let cfg2 = thurm_config::Config::parse(&after_overwrite).unwrap();
    assert_eq!(cfg2.font.size, 14.0);
    assert_eq!(
        cfg2.keybindings.get("cmd+d").map(String::as_str),
        Some("split_right")
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn rejects_oversized_malformed_symlink_directory_and_fifo_files() {
    let dir = temp_dir("safety");
    let out = dir.join("config.toml");

    // 1. Oversized (> 256 KiB)
    let big = dir.join("kitty.conf");
    let payload = "font_size 14\n".repeat((MAX_CONFIG_BYTES / 10) + 100);
    std::fs::write(&big, payload).unwrap();
    let err = execute_migration(&MigrateArgs {
        from: FromTool::Kitty,
        path: Some(big),
        output: Some(out.clone()),
        apply: false,
        dry_run: true,
        overwrite: false,
    })
    .unwrap_err();
    assert!(err.contains("256 KiB"), "unexpected error: {err}");

    // 2. Malformed inputs
    let bad_toml = dir.join("alacritty.toml");
    std::fs::write(&bad_toml, "[font\nsize = ").unwrap();
    assert!(
        execute_migration(&MigrateArgs {
            from: FromTool::Alacritty,
            path: Some(bad_toml),
            output: Some(out.clone()),
            apply: false,
            dry_run: true,
            overwrite: false,
        })
        .is_err()
    );

    let bad_kdl = dir.join("config.kdl");
    std::fs::write(&bad_kdl, "keybinds { shared { ").unwrap();
    assert!(
        execute_migration(&MigrateArgs {
            from: FromTool::Zellij,
            path: Some(bad_kdl),
            output: Some(out.clone()),
            apply: false,
            dry_run: true,
            overwrite: false,
        })
        .is_err()
    );

    let bad_plist = dir.join("com.googlecode.iterm2.plist");
    std::fs::write(&bad_plist, "<plist><dict><key>x</key>").unwrap();
    assert!(
        execute_migration(&MigrateArgs {
            from: FromTool::Iterm2,
            path: Some(bad_plist),
            output: Some(out.clone()),
            apply: false,
            dry_run: true,
            overwrite: false,
        })
        .is_err()
    );

    // 3. Source symlink rejected
    let real_src = dir.join("real.conf");
    std::fs::write(&real_src, "font_size 14\n").unwrap();
    let link_src = dir.join("kitty_link.conf");
    std::os::unix::fs::symlink(&real_src, &link_src).unwrap();
    let sym_err = execute_migration(&MigrateArgs {
        from: FromTool::Kitty,
        path: Some(link_src),
        output: Some(out.clone()),
        apply: false,
        dry_run: true,
        overwrite: false,
    })
    .unwrap_err();
    assert!(sym_err.contains("symlink"), "unexpected error: {sym_err}");

    // 4. Directory rejected
    let sub = dir.join("subdir");
    std::fs::create_dir(&sub).unwrap();
    assert!(
        execute_migration(&MigrateArgs {
            from: FromTool::Kitty,
            path: Some(sub),
            output: Some(out.clone()),
            apply: false,
            dry_run: true,
            overwrite: false,
        })
        .is_err()
    );

    // 5. FIFO rejected without hanging
    let fifo = dir.join("fifo.conf");
    let c_fifo = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
    assert_eq!(rc, 0);
    let fifo_err = execute_migration(&MigrateArgs {
        from: FromTool::Kitty,
        path: Some(fifo),
        output: Some(out.clone()),
        apply: false,
        dry_run: true,
        overwrite: false,
    })
    .unwrap_err();
    assert!(
        fifo_err.contains("not a regular file"),
        "unexpected error: {fifo_err}"
    );

    // 6. Target symlink refused
    let real_out = dir.join("real_out.toml");
    std::fs::write(&real_out, "[font]\nsize = 12.0\n").unwrap();
    let link_out = dir.join("link_out.toml");
    std::os::unix::fs::symlink(&real_out, &link_out).unwrap();
    assert!(
        execute_migration(&MigrateArgs {
            from: FromTool::Kitty,
            path: Some(real_src),
            output: Some(link_out),
            apply: true,
            dry_run: false,
            overwrite: false,
        })
        .is_err()
    );
    assert_eq!(
        std::fs::read_to_string(&real_out).unwrap(),
        "[font]\nsize = 12.0\n"
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn out_of_bounds_values_are_skipped_and_output_stays_valid_config() {
    let dir = temp_dir("bounds");
    let src = dir.join("ghostty.conf");
    let out = dir.join("config.toml");

    std::fs::write(
        &src,
        "font-size = 9999\nbackground-opacity = 5.0\nbackground = not-a-color\ntheme = nonexistent-theme-xyz\nfont-family = Menlo\n",
    )
    .unwrap();

    let report = execute_migration(&MigrateArgs {
        from: FromTool::Ghostty,
        path: Some(src),
        output: Some(out.clone()),
        apply: true,
        dry_run: false,
        overwrite: false,
    })
    .unwrap();

    assert!(report.applied);
    assert!(report.warnings.len() >= 4);
    let cfg = thurm_config::Config::parse(&std::fs::read_to_string(&out).unwrap()).unwrap();
    assert_eq!(cfg.font.family, "Menlo");
    assert_eq!(cfg.font.size, 16.0);

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn json_report_and_cli_flags_work() {
    let dir = temp_dir("json");
    let src = dir.join("kitty.conf");
    let out = dir.join("config.toml");
    std::fs::write(&src, "font_size 17\nmap cmd+t new_tab\n").unwrap();

    let report = execute_migration(&MigrateArgs {
        from: FromTool::Auto,
        path: Some(src.clone()),
        output: Some(out.clone()),
        apply: false,
        dry_run: false,
        overwrite: false,
    })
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

    // CLI parser checks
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

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn auto_scan_detects_multiple_tools_and_reports_source_conflicts() {
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    struct XdgGuard(Option<std::ffi::OsString>);
    impl Drop for XdgGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.0 {
                    Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
                    None => std::env::remove_var("XDG_CONFIG_HOME"),
                }
            }
        }
    }
    let _lock = ENV_LOCK.lock().unwrap();
    let dir = temp_dir("autoscan");
    let xdg = dir.join("xdg");
    let ghostty_dir = xdg.join("ghostty");
    let zellij_dir = xdg.join("zellij");
    std::fs::create_dir_all(&ghostty_dir).unwrap();
    std::fs::create_dir_all(&zellij_dir).unwrap();
    std::fs::write(
        ghostty_dir.join("config"),
        "theme = nord\nscrollback-limit = 12000\n",
    )
    .unwrap();
    std::fs::write(
        zellij_dir.join("config.kdl"),
        "theme \"dracula\"\nscroll_buffer_size 50000\n",
    )
    .unwrap();

    let _guard = XdgGuard(std::env::var_os("XDG_CONFIG_HOME"));
    unsafe {
        std::env::set_var("XDG_CONFIG_HOME", &xdg);
    }

    let out = dir.join("config.toml");
    let report = execute_migration(&MigrateArgs {
        from: FromTool::Auto,
        path: None,
        output: Some(out.clone()),
        apply: true,
        dry_run: false,
        overwrite: false,
    })
    .unwrap();

    assert!(report.applied);
    assert!(report.sources.iter().any(|s| s.tool == Tool::Ghostty));
    assert!(report.sources.iter().any(|s| s.tool == Tool::Zellij));
    assert!(report.conflicts.iter().any(|c| c.kind == "source"
        && c.key == "colors.theme"
        && c.resolution == "skipped_source"));
    let cfg = thurm_config::Config::parse(&std::fs::read_to_string(&out).unwrap()).unwrap();
    // Ghostty has higher priority than Zellij in Tool::ALL_PRIORITY.
    assert_eq!(cfg.colors.theme.as_deref(), Some("nord"));
    assert_eq!(cfg.terminal.scrollback, 12000);

    let _ = std::fs::remove_dir_all(dir);
}
