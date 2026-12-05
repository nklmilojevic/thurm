use std::collections::BTreeMap;

use super::ParsedMigration;

const MAX_PLIST_DEPTH: usize = 32;

#[derive(Debug, Clone)]
enum PlistVal {
    Dict(BTreeMap<String, PlistVal>),
    Array(Vec<PlistVal>),
    Str(String),
    Int(i64),
    Real(f64),
    Bool(bool),
    Other,
}

impl PlistVal {
    fn as_dict(&self) -> Option<&BTreeMap<String, PlistVal>> {
        match self {
            Self::Dict(d) => Some(d),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[PlistVal]> {
        match self {
            Self::Array(a) => Some(a),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(n) => Some(*n),
            Self::Real(f) if f.is_finite() => Some(f.round() as i64),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Real(f) if f.is_finite() => Some(*f),
            Self::Int(n) => Some(*n as f64),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            Self::Int(n) => Some(*n != 0),
            _ => None,
        }
    }
}

pub fn parse(bytes: &[u8], path_hint: Option<&str>) -> Result<ParsedMigration, String> {
    let mut out = ParsedMigration::default();
    if bytes.starts_with(b"bplist00") {
        let hint = path_hint.unwrap_or("~/Library/Preferences/com.googlecode.iterm2.plist");
        let quoted_hint = format!("'{}'", hint.replace('\'', "'\\''"));
        out.warn(format!(
            "iTerm2 plist is binary (bplist00); convert a copy to XML first: `plutil -convert xml1 -o ~/iterm2.xml.plist {quoted_hint}` and run `thurm migrate --from iterm2 --path ~/iterm2.xml.plist`"
        ));
        return Ok(out);
    }

    let text = std::str::from_utf8(bytes)
        .map_err(|_| "iterm2 config is neither UTF-8 XML/JSON nor bplist00".to_owned())?;
    let trimmed = text.trim_start();

    let root = if trimmed.starts_with('{') || trimmed.starts_with('[') {
        let json: serde_json::Value = serde_json::from_str(trimmed)
            .map_err(|e| format!("iterm2 Dynamic Profile JSON error: {e}"))?;
        json_to_plist(&json, 0)?
    } else if trimmed.starts_with('<') {
        parse_xml_plist(trimmed)?
    } else {
        return Err("iterm2 config is not an XML plist or Dynamic Profile JSON".to_owned());
    };

    extract_from_root(&mut out, &root);
    out.finalize();
    Ok(out)
}

fn json_to_plist(val: &serde_json::Value, depth: usize) -> Result<PlistVal, String> {
    if depth > MAX_PLIST_DEPTH {
        return Err("iterm2 JSON nesting depth limit exceeded".to_owned());
    }
    Ok(match val {
        serde_json::Value::Null => PlistVal::Other,
        serde_json::Value::Bool(b) => PlistVal::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                PlistVal::Int(i)
            } else if let Some(f) = n.as_f64() {
                PlistVal::Real(f)
            } else {
                PlistVal::Other
            }
        }
        serde_json::Value::String(s) => PlistVal::Str(s.clone()),
        serde_json::Value::Array(arr) => {
            let mut items = Vec::with_capacity(arr.len());
            for item in arr {
                items.push(json_to_plist(item, depth + 1)?);
            }
            PlistVal::Array(items)
        }
        serde_json::Value::Object(obj) => {
            let mut map = BTreeMap::new();
            for (k, v) in obj {
                map.insert(k.clone(), json_to_plist(v, depth + 1)?);
            }
            PlistVal::Dict(map)
        }
    })
}

fn extract_from_root(out: &mut ParsedMigration, root: &PlistVal) {
    let Some(dict) = root.as_dict() else {
        out.warn("iterm2: expected root dictionary".to_owned());
        return;
    };

    if let Some(b) = dict
        .get("QuitWhenAllWindowsClosed")
        .and_then(PlistVal::as_bool)
    {
        out.set_bool("window.quit_after_last_window", b);
    }
    if let Some(b) = dict.get("CopySelection").and_then(PlistVal::as_bool) {
        out.set_bool("terminal.copy_on_select", b);
    }
    if dict
        .get("DimInactiveSplitPanes")
        .and_then(PlistVal::as_bool)
        .unwrap_or(false)
        && let Some(dim) = dict
            .get("SplitPaneDimmingAmount")
            .and_then(PlistVal::as_f64)
    {
        out.set_f64("window.unfocused_split_dim", dim.clamp(0.0, 1.0));
    }

    // Full plist (`New Bookmarks`), Dynamic Profiles JSON (`Profiles`), or `.itermcolors` (direct dict).
    let profile = if let Some(bookmarks) = dict.get("New Bookmarks").and_then(PlistVal::as_array) {
        let default_guid = dict.get("Default Bookmark Guid").and_then(PlistVal::as_str);
        pick_profile(bookmarks, default_guid)
    } else if let Some(profiles) = dict.get("Profiles").and_then(PlistVal::as_array) {
        pick_profile(profiles, None)
    } else {
        Some(dict)
    };

    let Some(profile) = profile else {
        out.warn("iterm2: no profiles found".to_owned());
        return;
    };

    extract_profile(out, profile);
}

fn pick_profile<'a>(
    list: &'a [PlistVal],
    default_guid: Option<&str>,
) -> Option<&'a BTreeMap<String, PlistVal>> {
    if let Some(guid) = default_guid {
        for item in list {
            if let Some(d) = item.as_dict()
                && d.get("Guid").and_then(PlistVal::as_str) == Some(guid)
            {
                return Some(d);
            }
        }
    }
    list.iter().find_map(PlistVal::as_dict)
}

fn extract_profile(out: &mut ParsedMigration, p: &BTreeMap<String, PlistVal>) {
    if let Some(font) = p.get("Normal Font").and_then(PlistVal::as_str) {
        parse_iterm_font(out, font);
    }
    if let Some(b) = p.get("ASCII Ligatures").and_then(PlistVal::as_bool) {
        out.set_bool("font.ligatures", b);
    }
    if let Some(lh) = p.get("Vertical Spacing").and_then(PlistVal::as_f64) {
        out.set_f64("font.line_height", lh);
    }

    if let Some(fg) = p.get("Foreground Color").and_then(extract_plist_color) {
        out.set_color("colors.foreground", &fg);
    }
    if let Some(bg) = p.get("Background Color").and_then(extract_plist_color) {
        out.set_color("colors.background", &bg);
    }
    if let Some(cur) = p.get("Cursor Color").and_then(extract_plist_color) {
        out.set_color("colors.cursor", &cur);
    }
    if let Some(ct) = p.get("Cursor Text Color").and_then(extract_plist_color) {
        out.set_color("colors.cursor_text", &ct);
    }
    if let Some(sbg) = p.get("Selection Color").and_then(extract_plist_color) {
        out.set_color("colors.selection_background", &sbg);
    }
    if let Some(sfg) = p.get("Selected Text Color").and_then(extract_plist_color) {
        out.set_color("colors.selection_foreground", &sfg);
    }
    for idx in 0..16 {
        let key = format!("Ansi {idx} Color");
        if let Some(hex) = p.get(&key).and_then(extract_plist_color) {
            out.set_palette_color(idx, &hex);
        }
    }

    if let Some(trans) = p.get("Transparency").and_then(PlistVal::as_f64) {
        let opacity = ((1.0 - trans.clamp(0.0, 1.0)) * 1000.0).round() / 1000.0;
        out.set_f64("window.opacity", opacity);
    }
    if let Some(blur) = p.get("Blur").and_then(PlistVal::as_bool) {
        if blur {
            let radius = p
                .get("Blur Radius")
                .and_then(PlistVal::as_f64)
                .map_or(20, |r| (r.round() as i64).clamp(1, 100));
            out.set_i64("window.blur", radius);
        } else {
            out.set_i64("window.blur", 0);
        }
    }
    if let Some(cols) = p.get("Columns").and_then(PlistVal::as_i64)
        && cols > 0
    {
        out.set_i64("window.columns", cols);
    }
    if let Some(rows) = p.get("Rows").and_then(PlistVal::as_i64)
        && rows > 0
    {
        out.set_i64("window.rows", rows);
    }

    if let Some(unlim) = p.get("Unlimited Scrollback").and_then(PlistVal::as_bool)
        && unlim
    {
        out.set_i64("terminal.scrollback", 10_000_000);
        out.warn("iterm2: Unlimited Scrollback mapped to Thurm's max 10000000 lines".to_owned());
    } else if let Some(lines) = p.get("Scrollback Lines").and_then(PlistVal::as_i64)
        && lines >= 0
    {
        out.set_i64("terminal.scrollback", lines);
    }

    if let Some(ct) = p.get("Cursor Type").and_then(PlistVal::as_i64) {
        match ct {
            0 => out.set_str("cursor.style", "underline"),
            1 => out.set_str("cursor.style", "beam"),
            2 => out.set_str("cursor.style", "block"),
            _ => out.warn(format!("iterm2: unknown Cursor Type {ct}")),
        }
    }
    if let Some(blink) = p.get("Blinking Cursor").and_then(PlistVal::as_bool) {
        out.set_bool("cursor.blink", blink);
    }

    let left_opt = p.get("Option Key Sends").and_then(PlistVal::as_i64);
    let right_opt = p.get("Right Option Key Sends").and_then(PlistVal::as_i64);
    if left_opt.is_some() || right_opt.is_some() {
        let is_alt = |v: Option<i64>| matches!(v, Some(1 | 2));
        let mapped = match (is_alt(left_opt), is_alt(right_opt)) {
            (true, true) => "both",
            (true, false) => "left",
            (false, true) => "right",
            (false, false) => "none",
        };
        out.set_str("window.option_as_alt", mapped);
    }

    if p.get("Custom Command").and_then(PlistVal::as_str) == Some("Yes")
        && let Some(cmd) = p.get("Command").and_then(PlistVal::as_str)
        && !cmd.trim().is_empty()
    {
        out.set_shell_cmd(cmd);
    }
    if let Some(term) = p.get("Terminal Type").and_then(PlistVal::as_str)
        && !term.trim().is_empty()
    {
        out.set_str("terminal.term", term.trim());
    }
    if let Some(b) = p.get("Copy Selection").and_then(PlistVal::as_bool) {
        out.set_bool("terminal.copy_on_select", b);
    }
    if let Some(prompt) = p.get("Prompt Before Closing 2").and_then(PlistVal::as_i64) {
        out.set_bool("window.confirm_close", prompt != 0);
    }
}

fn parse_iterm_font(out: &mut ParsedMigration, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Some((name, size_str)) = trimmed.rsplit_once(' ')
        && let Ok(size) = size_str.parse::<f64>()
    {
        let family = name.strip_suffix("-Regular").unwrap_or(name).trim();
        if !family.is_empty() {
            out.set_str("font.family", family);
        }
        out.set_f64("font.size", size);
    } else {
        let family = trimmed.strip_suffix("-Regular").unwrap_or(trimmed).trim();
        if !family.is_empty() {
            out.set_str("font.family", family);
        }
    }
}

fn extract_plist_color(val: &PlistVal) -> Option<String> {
    let d = val.as_dict()?;
    let r = d.get("Red Component")?.as_f64()?;
    let g = d.get("Green Component")?.as_f64()?;
    let b = d.get("Blue Component")?.as_f64()?;
    let to_u8 = |c: f64| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
    Some(format!("#{:02x}{:02x}{:02x}", to_u8(r), to_u8(g), to_u8(b)))
}

// --- Minimal, bounded XML plist parser ---

struct XmlCursor<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> XmlCursor<'a> {
    fn new(src: &'a str) -> Self {
        Self { src, pos: 0 }
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn skip_ws_and_prolog(&mut self) -> Result<(), String> {
        loop {
            while let Some(ch) = self.rest().chars().next() {
                if ch.is_whitespace() {
                    self.pos += ch.len_utf8();
                } else {
                    break;
                }
            }
            if self.rest().starts_with("<!--") {
                let end = self.rest()[4..]
                    .find("-->")
                    .ok_or("unterminated XML comment")?;
                self.pos += 4 + end + 3;
            } else if self.rest().starts_with("<?") {
                let end = self.rest()[2..]
                    .find("?>")
                    .ok_or("unterminated XML processing instruction")?;
                self.pos += 2 + end + 2;
            } else if self.rest().starts_with("<!DOCTYPE") || self.rest().starts_with("<!doctype") {
                let end = self.rest().find('>').ok_or("unterminated DOCTYPE")?;
                self.pos += end + 1;
            } else {
                break;
            }
        }
        Ok(())
    }

    fn read_tag(&mut self) -> Result<XmlTag<'a>, String> {
        self.skip_ws_and_prolog()?;
        if !self.rest().starts_with('<') {
            return Err("expected `<` in XML plist".to_owned());
        }
        self.pos += 1;
        let is_close = if self.rest().starts_with('/') {
            self.pos += 1;
            true
        } else {
            false
        };
        let end = self.rest().find('>').ok_or("unterminated XML tag")?;
        let raw = &self.rest()[..end];
        self.pos += end + 1;
        let (raw_trimmed, self_closing) = if let Some(stripped) = raw.strip_suffix('/') {
            (stripped.trim(), true)
        } else {
            (raw.trim(), false)
        };
        let name = raw_trimmed
            .split_whitespace()
            .next()
            .ok_or("empty XML tag")?;
        Ok(XmlTag {
            name,
            is_close,
            self_closing,
        })
    }

    fn read_text_until_close(&mut self, tag_name: &str) -> Result<String, String> {
        let mut raw = String::new();
        loop {
            if self.rest().is_empty() {
                return Err(format!("unclosed <{tag_name}> tag"));
            }
            if self.rest().starts_with("</") {
                let tag = self.read_tag()?;
                if tag.is_close && tag.name == tag_name {
                    return Ok(decode_xml_entities(&raw));
                }
                return Err(format!(
                    "mismatched closing tag </{}> inside <{tag_name}>",
                    tag.name
                ));
            }
            if let Some(lt) = self.rest().find('<') {
                raw.push_str(&self.rest()[..lt]);
                self.pos += lt;
                if self.rest().starts_with("<!--") {
                    let end = self.rest()[4..]
                        .find("-->")
                        .ok_or("unterminated XML comment")?;
                    self.pos += 4 + end + 3;
                } else if !self.rest().starts_with("</") {
                    return Err(format!("unexpected nested tag inside <{tag_name}>"));
                }
            } else {
                return Err(format!("unclosed <{tag_name}> tag"));
            }
        }
    }
}

struct XmlTag<'a> {
    name: &'a str,
    is_close: bool,
    self_closing: bool,
}

fn parse_xml_plist(src: &str) -> Result<PlistVal, String> {
    let mut cur = XmlCursor::new(src);
    let tag = cur.read_tag()?;
    if tag.is_close {
        return Err(format!("unexpected closing tag </{}>", tag.name));
    }
    if tag.name == "plist" {
        if tag.self_closing {
            return Err("empty <plist/>".to_owned());
        }
        let next = cur.read_tag()?;
        if next.is_close {
            return Err("empty <plist>".to_owned());
        }
        let val = parse_xml_element(&mut cur, next, 0)?;
        let close = cur.read_tag()?;
        if !close.is_close || close.name != "plist" {
            return Err("expected </plist>".to_owned());
        }
        Ok(val)
    } else {
        parse_xml_element(&mut cur, tag, 0)
    }
}

fn parse_xml_element(
    cur: &mut XmlCursor<'_>,
    tag: XmlTag<'_>,
    depth: usize,
) -> Result<PlistVal, String> {
    if depth > MAX_PLIST_DEPTH {
        return Err("XML plist nesting depth limit exceeded".to_owned());
    }
    match tag.name {
        "true" => {
            if !tag.self_closing {
                let _ = cur.read_text_until_close("true")?;
            }
            Ok(PlistVal::Bool(true))
        }
        "false" => {
            if !tag.self_closing {
                let _ = cur.read_text_until_close("false")?;
            }
            Ok(PlistVal::Bool(false))
        }
        "string" => {
            if tag.self_closing {
                Ok(PlistVal::Str(String::new()))
            } else {
                Ok(PlistVal::Str(cur.read_text_until_close("string")?))
            }
        }
        "integer" => {
            let txt = if tag.self_closing {
                String::new()
            } else {
                cur.read_text_until_close("integer")?
            };
            let n = txt
                .trim()
                .parse::<i64>()
                .map_err(|_| format!("invalid plist integer {txt:?}"))?;
            Ok(PlistVal::Int(n))
        }
        "real" => {
            let txt = if tag.self_closing {
                String::new()
            } else {
                cur.read_text_until_close("real")?
            };
            let n = txt
                .trim()
                .parse::<f64>()
                .map_err(|_| format!("invalid plist real {txt:?}"))?;
            Ok(PlistVal::Real(n))
        }
        "data" | "date" => {
            if !tag.self_closing {
                let _ = cur.read_text_until_close(tag.name)?;
            }
            Ok(PlistVal::Other)
        }
        "array" => {
            let mut items = Vec::new();
            if tag.self_closing {
                return Ok(PlistVal::Array(items));
            }
            loop {
                let next = cur.read_tag()?;
                if next.is_close {
                    if next.name == "array" {
                        return Ok(PlistVal::Array(items));
                    }
                    return Err(format!("expected </array>, got </{}>", next.name));
                }
                items.push(parse_xml_element(cur, next, depth + 1)?);
            }
        }
        "dict" => {
            let mut map = BTreeMap::new();
            if tag.self_closing {
                return Ok(PlistVal::Dict(map));
            }
            loop {
                let next = cur.read_tag()?;
                if next.is_close {
                    if next.name == "dict" {
                        return Ok(PlistVal::Dict(map));
                    }
                    return Err(format!("expected </dict>, got </{}>", next.name));
                }
                if next.name != "key" {
                    return Err(format!("expected <key> in <dict>, got <{}>", next.name));
                }
                let key = if next.self_closing {
                    String::new()
                } else {
                    cur.read_text_until_close("key")?
                };
                let val_tag = cur.read_tag()?;
                if val_tag.is_close {
                    return Err(format!("missing value for <key>{key}</key>"));
                }
                let val = parse_xml_element(cur, val_tag, depth + 1)?;
                map.insert(key, val);
            }
        }
        other => Err(format!("unexpected plist element <{other}>")),
    }
}

fn decode_xml_entities(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        if let Some(semi) = rest.as_bytes().iter().take(12).position(|&b| b == b';') {
            let entity = &rest[..semi];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &rest[semi + 1..];
            } else {
                out.push('&');
            }
        } else {
            out.push('&');
        }
    }
    out.push_str(rest);
    out
}
