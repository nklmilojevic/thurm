use super::ParsedMigration;
use crate::migrate::normalize::normalize_chord_parts;

pub fn parse(text: &str) -> Result<ParsedMigration, String> {
    let root: toml::Value =
        toml::from_str(text).map_err(|e| format!("alacritty TOML error: {e}"))?;
    let mut out = ParsedMigration::default();

    if root.get("general").and_then(|g| g.get("import")).is_some() || root.get("import").is_some() {
        out.warn("alacritty: external `import` files are not automatically followed".to_owned());
    }

    if let Some(font) = root.get("font").and_then(toml::Value::as_table) {
        if let Some(size) = as_f64(font.get("size")) {
            out.set_f64("font.size", size);
        }
        if let Some(normal) = font.get("normal").and_then(toml::Value::as_table) {
            if let Some(fam) = normal.get("family").and_then(toml::Value::as_str) {
                out.set_str("font.family", fam);
            }
            if let Some(style) = normal.get("style").and_then(toml::Value::as_str) {
                out.set_str("font.style", style);
            }
        }
        if let Some(fam) = font
            .get("bold")
            .and_then(|v| v.get("family"))
            .and_then(toml::Value::as_str)
        {
            out.set_str("font.family_bold", fam);
        }
        if let Some(fam) = font
            .get("italic")
            .and_then(|v| v.get("family"))
            .and_then(toml::Value::as_str)
        {
            out.set_str("font.family_italic", fam);
        }
        if let Some(fam) = font
            .get("bold_italic")
            .and_then(|v| v.get("family"))
            .and_then(toml::Value::as_str)
        {
            out.set_str("font.family_bold_italic", fam);
        }
        if let Some(ox) = font
            .get("offset")
            .and_then(|v| v.get("x"))
            .and_then(as_f64_opt)
            && ox != 0.0
        {
            out.set_f64("font.letter_spacing", ox);
        }
    }

    if let Some(colors) = root.get("colors").and_then(toml::Value::as_table) {
        if let Some(primary) = colors.get("primary").and_then(toml::Value::as_table) {
            if let Some(fg) = primary.get("foreground").and_then(toml::Value::as_str) {
                out.set_color("colors.foreground", fg);
            }
            if let Some(bg) = primary.get("background").and_then(toml::Value::as_str) {
                out.set_color("colors.background", bg);
            }
        }
        if let Some(cursor) = colors.get("cursor").and_then(toml::Value::as_table) {
            if let Some(c) = cursor.get("cursor").and_then(toml::Value::as_str)
                && c != "CellForeground"
                && c != "CellBackground"
            {
                out.set_color("colors.cursor", c);
            }
            if let Some(t) = cursor.get("text").and_then(toml::Value::as_str)
                && t != "CellForeground"
                && t != "CellBackground"
            {
                out.set_color("colors.cursor_text", t);
            }
        }
        if let Some(sel) = colors.get("selection").and_then(toml::Value::as_table) {
            if let Some(fg) = sel.get("text").and_then(toml::Value::as_str)
                && fg != "CellForeground"
                && fg != "CellBackground"
            {
                out.set_color("colors.selection_foreground", fg);
            }
            if let Some(bg) = sel.get("background").and_then(toml::Value::as_str)
                && bg != "CellForeground"
                && bg != "CellBackground"
            {
                out.set_color("colors.selection_background", bg);
            }
        }
        const NAMES: [&str; 8] = [
            "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
        ];
        if let Some(normal) = colors.get("normal").and_then(toml::Value::as_table) {
            for (i, name) in NAMES.iter().enumerate() {
                if let Some(c) = normal.get(*name).and_then(toml::Value::as_str) {
                    out.set_palette_color(i, c);
                }
            }
        }
        if let Some(bright) = colors.get("bright").and_then(toml::Value::as_table) {
            for (i, name) in NAMES.iter().enumerate() {
                if let Some(c) = bright.get(*name).and_then(toml::Value::as_str) {
                    out.set_palette_color(8 + i, c);
                }
            }
        }
        if let Some(b) = colors
            .get("draw_bold_text_with_bright_colors")
            .and_then(toml::Value::as_bool)
        {
            out.set_bool("colors.bold_is_bright", b);
        }
    }

    if let Some(window) = root.get("window").and_then(toml::Value::as_table) {
        if let Some(op) = as_f64(window.get("opacity")) {
            out.set_f64("window.opacity", op);
        }
        if let Some(blur) = window.get("blur").and_then(toml::Value::as_bool) {
            out.set_i64("window.blur", if blur { 20 } else { 0 });
        }
        if let Some(pad) = window.get("padding").and_then(toml::Value::as_table) {
            if let Some(x) = as_f64(pad.get("x")) {
                out.set_f64("window.padding_x", x);
            }
            if let Some(y) = as_f64(pad.get("y")) {
                out.set_f64("window.padding_y", y);
            }
        }
        if let Some(dim) = window.get("dimensions").and_then(toml::Value::as_table) {
            if let Some(cols) = dim.get("columns").and_then(toml::Value::as_integer)
                && cols > 0
            {
                out.set_i64("window.columns", cols);
            }
            if let Some(rows) = dim.get("lines").and_then(toml::Value::as_integer)
                && rows > 0
            {
                out.set_i64("window.rows", rows);
            }
        }
        if let Some(opt) = window.get("option_as_alt").and_then(toml::Value::as_str) {
            match opt.to_ascii_lowercase().as_str() {
                "onlyleft" | "only_left" | "left" => out.set_str("window.option_as_alt", "left"),
                "onlyright" | "only_right" | "right" => {
                    out.set_str("window.option_as_alt", "right")
                }
                "both" => out.set_str("window.option_as_alt", "both"),
                "none" => out.set_str("window.option_as_alt", "none"),
                _ => out.warn(format!("alacritty: unknown option_as_alt {opt:?}")),
            }
        }
    }

    if let Some(cursor) = root.get("cursor").and_then(toml::Value::as_table)
        && let Some(style) = cursor.get("style")
    {
        if let Some(shape) = style.get("shape").and_then(toml::Value::as_str) {
            map_cursor_shape(&mut out, shape);
        } else if let Some(shape) = style.as_str() {
            map_cursor_shape(&mut out, shape);
        }
        if let Some(blink) = style.get("blinking").and_then(toml::Value::as_str) {
            match blink.to_ascii_lowercase().as_str() {
                "never" | "off" => out.set_bool("cursor.blink", false),
                "on" | "always" => out.set_bool("cursor.blink", true),
                _ => out.warn(format!("alacritty: unknown cursor blinking {blink:?}")),
            }
        }
    }

    if let Some(scrolling) = root.get("scrolling").and_then(toml::Value::as_table) {
        if let Some(hist) = scrolling.get("history").and_then(toml::Value::as_integer) {
            out.set_i64("terminal.scrollback", hist);
        }
        if let Some(mult) = as_f64(scrolling.get("multiplier")) {
            out.set_f64("terminal.scroll_multiplier", mult);
        }
    }

    if let Some(sel) = root.get("selection").and_then(toml::Value::as_table)
        && let Some(b) = sel.get("save_to_clipboard").and_then(toml::Value::as_bool)
    {
        out.set_bool("terminal.copy_on_select", b);
    }

    if let Some(term) = root.get("terminal").and_then(toml::Value::as_table) {
        if let Some(shell) = term.get("shell") {
            parse_shell_value(&mut out, shell);
        }
        if let Some(osc52) = term.get("osc52").and_then(toml::Value::as_str) {
            match osc52.to_ascii_lowercase().as_str() {
                "disabled" => out.set_str("terminal.osc52", "disabled"),
                "onlycopy" => out.set_str("terminal.osc52", "copy"),
                "onlypaste" => out.set_str("terminal.osc52", "paste"),
                "copypaste" => out.set_str("terminal.osc52", "copy-paste"),
                _ => out.warn(format!("alacritty: unknown osc52 mode {osc52:?}")),
            }
        }
    } else if let Some(shell) = root.get("shell") {
        parse_shell_value(&mut out, shell);
    }

    if let Some(env_tbl) = root.get("env").and_then(toml::Value::as_table) {
        for (k, v) in env_tbl {
            if let Some(val) = v.as_str() {
                if k == "TERM" {
                    out.set_str("terminal.term", val);
                } else {
                    out.set_str(&format!("terminal.env.{k}"), val);
                }
            }
        }
    }

    if let Some(bindings) = root
        .get("keyboard")
        .and_then(|k| k.get("bindings"))
        .and_then(toml::Value::as_array)
    {
        for entry in bindings {
            let Some(tbl) = entry.as_table() else {
                continue;
            };
            let Some(key) = tbl.get("key").and_then(toml::Value::as_str) else {
                continue;
            };
            if let Some(mode) = tbl.get("mode").and_then(toml::Value::as_str) {
                out.warn(format!(
                    "alacritty: modal keyboard binding (key={key:?}, mode={mode:?}) skipped"
                ));
                continue;
            }
            let mods_raw = tbl.get("mods").and_then(toml::Value::as_str).unwrap_or("");
            let mods: Vec<&str> = mods_raw
                .split('|')
                .map(str::trim)
                .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("none"))
                .collect();
            let norm_key = if key.len() == 1 && key.is_ascii() {
                key.to_ascii_lowercase()
            } else {
                key.to_owned()
            };
            let Some(chord) = normalize_chord_parts(&mods, &norm_key) else {
                out.warn(format!(
                    "alacritty: unsupported keyboard binding key={key:?} mods={mods_raw:?}"
                ));
                continue;
            };
            let Some(action) = tbl.get("action").and_then(toml::Value::as_str) else {
                out.warn(format!(
                    "alacritty: keyboard binding {chord} uses chars/command (no direct action)"
                ));
                continue;
            };
            let Some(mapped) = map_alacritty_action(action) else {
                out.warn(format!(
                    "alacritty: unmapped keyboard action {action:?} for {chord}"
                ));
                continue;
            };
            out.add_keybinding(&chord, mapped);
        }
    }

    Ok(out)
}

fn as_f64(v: Option<&toml::Value>) -> Option<f64> {
    v.and_then(|val| {
        val.as_float()
            .or_else(|| val.as_integer().map(|i| i as f64))
    })
}

fn as_f64_opt(v: &toml::Value) -> Option<f64> {
    v.as_float().or_else(|| v.as_integer().map(|i| i as f64))
}

fn map_cursor_shape(out: &mut ParsedMigration, shape: &str) {
    match shape.to_ascii_lowercase().as_str() {
        "block" => out.set_str("cursor.style", "block"),
        "beam" => out.set_str("cursor.style", "beam"),
        "underline" => out.set_str("cursor.style", "underline"),
        _ => out.warn(format!("alacritty: unknown cursor shape {shape:?}")),
    }
}

fn parse_shell_value(out: &mut ParsedMigration, v: &toml::Value) {
    if let Some(s) = v.as_str() {
        out.set_shell_cmd(s);
    } else if let Some(tbl) = v.as_table()
        && let Some(prog) = tbl.get("program").and_then(toml::Value::as_str)
    {
        let mut argv = vec![prog.to_owned()];
        if let Some(args) = tbl.get("args").and_then(toml::Value::as_array) {
            for a in args {
                if let Some(s) = a.as_str() {
                    argv.push(s.to_owned());
                }
            }
        }
        out.set_str_list("terminal.shell", argv);
    }
}

fn map_alacritty_action(action: &str) -> Option<&'static str> {
    match action {
        "CreateNewTab" => Some("new_tab"),
        "CreateNewWindow" => Some("new_workspace"),
        "SelectNextTab" => Some("next_tab"),
        "SelectPreviousTab" => Some("previous_tab"),
        "SelectTab1" => Some("select_tab_1"),
        "SelectTab2" => Some("select_tab_2"),
        "SelectTab3" => Some("select_tab_3"),
        "SelectTab4" => Some("select_tab_4"),
        "SelectTab5" => Some("select_tab_5"),
        "SelectTab6" => Some("select_tab_6"),
        "SelectTab7" => Some("select_tab_7"),
        "SelectTab8" => Some("select_tab_8"),
        "SelectLastTab" => Some("select_last_tab"),
        "Copy" => Some("copy"),
        "Paste" => Some("paste"),
        "IncreaseFontSize" => Some("increase_font_size"),
        "DecreaseFontSize" => Some("decrease_font_size"),
        "ResetFontSize" => Some("reset_font_size"),
        "ClearHistory" => Some("clear_scrollback"),
        "SearchForward" | "SearchBackward" => Some("find"),
        "ToggleFullscreen" | "ToggleSimpleFullscreen" => Some("toggle_fullscreen"),
        "Quit" => Some("quit"),
        "Hide" => Some("hide"),
        "HideOtherApplications" => Some("hide_others"),
        "Minimize" => Some("minimize"),
        "None" => Some("none"),
        _ => None,
    }
}
