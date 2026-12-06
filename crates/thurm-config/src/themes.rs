//! Color themes: Thurm's own, plus a collection of several hundred (from iTerm2-Color-Schemes,
//! MIT, as Ghostty bundles them) embedded from `themes/`. Colors are `0xRRGGBB`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Theme {
    pub name: String,
    pub foreground: u32,
    pub background: u32,
    pub cursor: u32,
    pub cursor_text: u32,
    pub selection_foreground: u32,
    pub selection_background: u32,
    /// ANSI 0-15.
    pub palette: [u32; 16],
}

/// File format for user themes: same fields, colors as strings.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ThemeFile {
    name: Option<String>,
    foreground: String,
    background: String,
    cursor: Option<String>,
    cursor_text: Option<String>,
    selection_foreground: Option<String>,
    selection_background: Option<String>,
    palette: Vec<String>,
}

impl Theme {
    /// Whether the background is dark (relative luminance below 0.5).
    pub fn is_dark(&self) -> bool {
        let lin = |c: u32| {
            let v = (c & 0xff) as f64 / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        let bg = self.background;
        let l = 0.2126 * lin(bg >> 16) + 0.7152 * lin(bg >> 8) + 0.0722 * lin(bg);
        l < 0.5
    }

    /// A theme file: Thurm's TOML, or the collection's `key = value` format.
    pub fn load_file(path: &Path) -> Result<Theme, String> {
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        let fallback_name = path.display().to_string();
        Self::parse_toml_or_collection(&text, &fallback_name)
    }

    fn parse_toml_or_collection(text: &str, fallback_name: &str) -> Result<Theme, String> {
        let f: ThemeFile = match toml::from_str(text) {
            Ok(f) => f,
            Err(e) => {
                return Theme::parse_collection(fallback_name, text).map_err(|_| e.to_string());
            }
        };
        let c = |s: &str| parse_color(s).ok_or_else(|| format!("bad color {s:?}"));
        let fg = c(&f.foreground)?;
        let bg = c(&f.background)?;
        if f.palette.len() != 16 {
            return Err("palette needs 16 colors".into());
        }
        let mut palette = [0; 16];
        for (i, p) in f.palette.iter().enumerate() {
            palette[i] = c(p)?;
        }
        let opt =
            |s: &Option<String>, d: u32| s.as_deref().map(c).transpose().map(|v| v.unwrap_or(d));
        Ok(Theme {
            name: f.name.unwrap_or_else(|| fallback_name.to_owned()),
            foreground: fg,
            background: bg,
            cursor: opt(&f.cursor, fg)?,
            cursor_text: opt(&f.cursor_text, bg)?,
            selection_foreground: opt(&f.selection_foreground, bg)?,
            selection_background: opt(&f.selection_background, fg)?,
            palette,
        })
    }
}

impl Theme {
    /// The collection's format: `palette = N=#rrggbb`, `background = #rrggbb`, `foreground`,
    /// `cursor-color`, `cursor-text`, `selection-background`, `selection-foreground`. Missing
    /// palette entries come from Thurm's default theme.
    pub fn parse_collection(name: &str, text: &str) -> Result<Theme, String> {
        let base = builtin(DEFAULT_THEME).expect("default theme");
        let color = |v: &str| parse_color(v.trim()).ok_or_else(|| format!("bad color {v:?}"));
        let (mut fg, mut bg) = (None, None);
        let (mut cursor, mut cursor_text, mut sel_fg, mut sel_bg) = (None, None, None, None);
        let mut palette = base.palette;
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key.trim() {
                "palette" => {
                    let (i, c) = value
                        .split_once('=')
                        .ok_or_else(|| format!("bad palette entry {value:?}"))?;
                    let i: usize = i
                        .trim()
                        .parse()
                        .map_err(|_| format!("bad palette index {i:?}"))?;
                    if i < 16 {
                        palette[i] = color(c)?;
                    }
                }
                "background" => bg = Some(color(value)?),
                "foreground" => fg = Some(color(value)?),
                "cursor-color" => cursor = Some(color(value)?),
                "cursor-text" => cursor_text = Some(color(value)?),
                "selection-background" => sel_bg = Some(color(value)?),
                "selection-foreground" => sel_fg = Some(color(value)?),
                _ => {}
            }
        }
        let fg = fg.ok_or("no foreground")?;
        let bg = bg.ok_or("no background")?;
        Ok(Theme {
            name: name.to_owned(),
            foreground: fg,
            background: bg,
            cursor: cursor.unwrap_or(fg),
            cursor_text: cursor_text.unwrap_or(bg),
            selection_foreground: sel_fg.unwrap_or(bg),
            selection_background: sel_bg.unwrap_or(fg),
            palette,
        })
    }
}

mod collection {
    include!(concat!(env!("OUT_DIR"), "/themes.rs"));
}

macro_rules! theme {
    ($name:expr, fg $fg:expr, bg $bg:expr, cursor $cur:expr, ctext $ct:expr, sfg $sfg:expr, sbg $sbg:expr, [$($p:expr),* $(,)?]) => {
        Theme {
            name: $name.to_string(),
            foreground: $fg,
            background: $bg,
            cursor: $cur,
            cursor_text: $ct,
            selection_foreground: $sfg,
            selection_background: $sbg,
            palette: [$($p),*],
        }
    };
}

fn all() -> Vec<Theme> {
    vec![
        // Default: cool steel on near-black, with a liquid-metal accent.
        theme!("thurm", fg 0xd6dde6, bg 0x0e1116, cursor 0x9fb4c8, ctext 0x0e1116, sfg 0x0e1116, sbg 0x9fb4c8, [
            0x1b2029, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xc8d0da,
            0x4b5263, 0xff7b86, 0xb5e890, 0xffd68a, 0x82c4ff, 0xde9bf0, 0x7fd3de, 0xffffff,
        ]),
        theme!("thurm-light", fg 0x24292f, bg 0xfafbfc, cursor 0x3b5b7a, ctext 0xfafbfc, sfg 0x24292f, sbg 0xc8d9ea, [
            0x24292f, 0xcf222e, 0x116329, 0x7d4e00, 0x0969da, 0x8250df, 0x1b7c83, 0x6e7781,
            0x57606a, 0xa40e26, 0x1a7f37, 0x633c01, 0x218bff, 0xa475f9, 0x3192aa, 0x8c959f,
        ]),
        theme!("tokyo-night", fg 0xc0caf5, bg 0x1a1b26, cursor 0xc0caf5, ctext 0x1a1b26, sfg 0xc0caf5, sbg 0x33467c, [
            0x15161e, 0xf7768e, 0x9ece6a, 0xe0af68, 0x7aa2f7, 0xbb9af7, 0x7dcfff, 0xa9b1d6,
            0x414868, 0xf7768e, 0x9ece6a, 0xe0af68, 0x7aa2f7, 0xbb9af7, 0x7dcfff, 0xc0caf5,
        ]),
        theme!("catppuccin-mocha", fg 0xcdd6f4, bg 0x1e1e2e, cursor 0xf5e0dc, ctext 0x1e1e2e, sfg 0x1e1e2e, sbg 0xf5e0dc, [
            0x45475a, 0xf38ba8, 0xa6e3a1, 0xf9e2af, 0x89b4fa, 0xf5c2e7, 0x94e2d5, 0xbac2de,
            0x585b70, 0xf38ba8, 0xa6e3a1, 0xf9e2af, 0x89b4fa, 0xf5c2e7, 0x94e2d5, 0xa6adc8,
        ]),
        theme!("catppuccin-latte", fg 0x4c4f69, bg 0xeff1f5, cursor 0xdc8a78, ctext 0xeff1f5, sfg 0xeff1f5, sbg 0xdc8a78, [
            0x5c5f77, 0xd20f39, 0x40a02b, 0xdf8e1d, 0x1e66f5, 0xea76cb, 0x179299, 0xacb0be,
            0x6c6f85, 0xd20f39, 0x40a02b, 0xdf8e1d, 0x1e66f5, 0xea76cb, 0x179299, 0xbcc0cc,
        ]),
        theme!("gruvbox-dark", fg 0xebdbb2, bg 0x282828, cursor 0xebdbb2, ctext 0x282828, sfg 0x282828, sbg 0xebdbb2, [
            0x282828, 0xcc241d, 0x98971a, 0xd79921, 0x458588, 0xb16286, 0x689d6a, 0xa89984,
            0x928374, 0xfb4934, 0xb8bb26, 0xfabd2f, 0x83a598, 0xd3869b, 0x8ec07c, 0xebdbb2,
        ]),
        theme!("dracula", fg 0xf8f8f2, bg 0x282a36, cursor 0xf8f8f2, ctext 0x282a36, sfg 0xf8f8f2, sbg 0x44475a, [
            0x21222c, 0xff5555, 0x50fa7b, 0xf1fa8c, 0xbd93f9, 0xff79c6, 0x8be9fd, 0xf8f8f2,
            0x6272a4, 0xff6e6e, 0x69ff94, 0xffffa5, 0xd6acff, 0xff92df, 0xa4ffff, 0xffffff,
        ]),
        theme!("nord", fg 0xd8dee9, bg 0x2e3440, cursor 0xd8dee9, ctext 0x2e3440, sfg 0xd8dee9, sbg 0x434c5e, [
            0x3b4252, 0xbf616a, 0xa3be8c, 0xebcb8b, 0x81a1c1, 0xb48ead, 0x88c0d0, 0xe5e9f0,
            0x4c566a, 0xbf616a, 0xa3be8c, 0xebcb8b, 0x81a1c1, 0xb48ead, 0x8fbcbb, 0xeceff4,
        ]),
        theme!("solarized-dark", fg 0x839496, bg 0x002b36, cursor 0x93a1a1, ctext 0x002b36, sfg 0x93a1a1, sbg 0x073642, [
            0x073642, 0xdc322f, 0x859900, 0xb58900, 0x268bd2, 0xd33682, 0x2aa198, 0xeee8d5,
            0x002b36, 0xcb4b16, 0x586e75, 0x657b83, 0x839496, 0x6c71c4, 0x93a1a1, 0xfdf6e3,
        ]),
    ]
}

/// One of Thurm's own themes.
fn builtin(name: &str) -> Option<Theme> {
    all()
        .into_iter()
        .find(|t| t.name.eq_ignore_ascii_case(name))
}

/// A theme by name: Thurm's own first, then the collection (names as its files, e.g.
/// "Catppuccin Mocha"; case doesn't matter).
pub fn builtin_theme(name: &str) -> Option<Theme> {
    builtin(name).or_else(|| {
        let (n, text) = collection::THEMES
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))?;
        Theme::parse_collection(n, text).ok()
    })
}

/// Thurm's own themes, then the collection (alphabetical).
pub fn builtin_theme_names() -> Vec<String> {
    all()
        .into_iter()
        .map(|t| t.name)
        .chain(collection::THEMES.iter().map(|(n, _)| (*n).to_owned()))
        .collect()
}

/// Whether `name` is one of Thurm's own themes (not from the collection).
pub fn is_own_theme(name: &str) -> bool {
    builtin(name).is_some()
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

/// A built-in theme by name, a saved custom theme in `<config_dir>/themes/<name>.toml`,
/// or a theme file by path.
pub fn load_theme(name: &str) -> Result<Theme, String> {
    if validate_custom_theme_name(name).is_ok()
        && let Ok(t) = load_custom_theme_in(&crate::paths::themes_dir(), name)
    {
        return Ok(t);
    }
    if let Some(t) = builtin_theme(name) {
        return Ok(t);
    }
    Theme::load_file(&crate::paths::expand_home(name))
        .map_err(|e| format!("unknown theme {name:?}: {e}"))
}

pub const MAX_CUSTOM_THEME_NAME_LEN: usize = 64;
pub const MAX_CUSTOM_THEMES: usize = 512;
#[cfg(unix)]
const MAX_THEME_FILE_BYTES: usize = 256 * 1024;

/// Strictly validates a custom theme name: non-empty, `<= 64` chars, `[A-Za-z0-9 _.-]`,
/// must not start or end with `.`, and must not contain `/`, `\`, `..`, NUL, or control characters.
pub fn validate_custom_theme_name(name: &str) -> Result<&str, String> {
    if name.is_empty() || name.trim().is_empty() {
        return Err("theme name cannot be empty".into());
    }
    if name.trim() != name {
        return Err("theme name must not have leading or trailing whitespace".into());
    }
    if name.len() > MAX_CUSTOM_THEME_NAME_LEN {
        return Err(format!(
            "theme name must be at most {MAX_CUSTOM_THEME_NAME_LEN} characters"
        ));
    }
    if name.starts_with('.') {
        return Err("theme name must not start with '.'".into());
    }
    if name.ends_with('.') {
        return Err("theme name must not end with '.'".into());
    }
    if name.contains("..") {
        return Err("theme name must not contain '..'".into());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '.' | '-'))
    {
        return Err("theme name may only contain letters, numbers, spaces, '_', '.', and '-'".into());
    }
    Ok(name)
}

#[derive(Serialize)]
struct ThemeFileOut<'a> {
    name: &'a str,
    foreground: String,
    background: String,
    cursor: String,
    cursor_text: String,
    selection_foreground: String,
    selection_background: String,
    palette: Vec<String>,
}

fn format_hex_rgb(rgb: u32) -> String {
    format!("#{:06x}", rgb & 0x00ff_ffff)
}

/// Serializes `theme` as valid Thurm TOML after strictly validating `theme.name`.
pub fn format_theme_toml(theme: &Theme) -> Result<String, String> {
    let name = validate_custom_theme_name(&theme.name)?;
    let out = ThemeFileOut {
        name,
        foreground: format_hex_rgb(theme.foreground),
        background: format_hex_rgb(theme.background),
        cursor: format_hex_rgb(theme.cursor),
        cursor_text: format_hex_rgb(theme.cursor_text),
        selection_foreground: format_hex_rgb(theme.selection_foreground),
        selection_background: format_hex_rgb(theme.selection_background),
        palette: theme.palette.iter().copied().map(format_hex_rgb).collect(),
    };
    toml::to_string_pretty(&out).map_err(|e| e.to_string())
}

/// Atomically writes `theme` into `<config_dir>/themes/<name>.toml`.
pub fn save_custom_theme(theme: &Theme) -> Result<PathBuf, String> {
    save_custom_theme_in(&crate::paths::themes_dir(), theme)
}

/// Atomically writes `theme` into `dir/<name>.toml` with `0o700` dir, `O_NOFOLLOW`, `0o600` temp
/// file, `fsync`, and `renameat` (on Unix).
pub fn save_custom_theme_in(dir: &Path, theme: &Theme) -> Result<PathBuf, String> {
    let name = validate_custom_theme_name(&theme.name)?;
    let toml_text = format_theme_toml(theme)?;
    // Verify round-trip parse before touching disk.
    let _ = Theme::parse_toml_or_collection(&toml_text, name)?;
    let dst_name = format!("{name}.toml");
    let dst_path = dir.join(&dst_name);
    write_theme_file_atomic(dir, &dst_name, toml_text.as_bytes())?;
    Ok(dst_path)
}

/// Loads `<name>.toml` from `dir` without following symlinks.
pub fn load_custom_theme_in(dir: &Path, name: &str) -> Result<Theme, String> {
    let name = validate_custom_theme_name(name)?;
    let file_name = format!("{name}.toml");
    let text = read_theme_file_nofollow(dir, &file_name)?;
    let mut theme = Theme::parse_toml_or_collection(&text, name)?;
    theme.name = name.to_owned();
    Ok(theme)
}

/// Custom themes saved in `dir` (`*.toml` regular non-symlink files with valid names), bounded
/// to `MAX_CUSTOM_THEMES` entries and rejecting symlinked `dir`.
pub fn custom_themes_in(dir: &Path) -> Vec<Theme> {
    #[cfg(unix)]
    let dir_fd = match open_dir_nofollow(dir) {
        Ok(fd) => fd,
        Err(_) => return Vec::new(),
    };
    #[cfg(not(unix))]
    if std::fs::symlink_metadata(dir)
        .map(|m| m.file_type().is_symlink() || !m.is_dir())
        .unwrap_or(true)
    {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let max_scanned = MAX_CUSTOM_THEMES.saturating_mul(8);
    for (scanned, entry) in entries.flatten().enumerate() {
        if scanned >= max_scanned || out.len() >= MAX_CUSTOM_THEMES {
            break;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let file_name = entry.file_name();
        let Some(fname) = file_name.to_str() else {
            continue;
        };
        let Some(stem) = fname.strip_suffix(".toml") else {
            continue;
        };
        if validate_custom_theme_name(stem).is_err() {
            continue;
        }
        #[cfg(unix)]
        let parsed = read_theme_file_nofollow_at(dir_fd.0, &dir.join(fname), fname)
            .and_then(|text| Theme::parse_toml_or_collection(&text, stem));
        #[cfg(not(unix))]
        let parsed = read_theme_file_nofollow(dir, fname)
            .and_then(|text| Theme::parse_toml_or_collection(&text, stem));
        if let Ok(mut theme) = parsed {
            theme.name = stem.to_owned();
            out.push(theme);
        }
    }
    out.sort_by_key(|a| a.name.to_ascii_lowercase());
    out
}

#[cfg(unix)]
struct OwnedFd(libc::c_int);

#[cfg(unix)]
impl Drop for OwnedFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe { libc::close(self.0) };
        }
    }
}

#[cfg(unix)]
fn open_dir_nofollow(dir: &Path) -> Result<OwnedFd, String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c_dir = CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| "invalid directory path (contains NUL)".to_owned())?;
    let fd = unsafe {
        libc::open(
            c_dir.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(format!(
            "{}: {}",
            dir.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(OwnedFd(fd))
}

#[cfg(unix)]
fn write_theme_file_atomic(dir: &Path, file_name: &str, contents: &[u8]) -> Result<(), String> {
    use std::ffi::CString;
    use std::os::unix::fs::DirBuilderExt;

    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!("{}: not a regular directory", dir.display()));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            builder.mode(0o700);
            builder
                .create(dir)
                .map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    }

    let dir_fd = open_dir_nofollow(dir)?;
    if unsafe { libc::fchmod(dir_fd.0, 0o700 as libc::mode_t) } != 0 {
        return Err(format!(
            "{}: {}",
            dir.display(),
            std::io::Error::last_os_error()
        ));
    }

    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp_name = format!(".{file_name}.tmp.{}-{seq}", std::process::id());
    let c_tmp = CString::new(tmp_name.as_bytes()).map_err(|_| "invalid temp name".to_owned())?;
    let c_dst = CString::new(file_name.as_bytes()).map_err(|_| "invalid theme file name".to_owned())?;

    let tmp_fd = unsafe {
        libc::openat(
            dir_fd.0,
            c_tmp.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if tmp_fd < 0 {
        return Err(format!(
            "{}: {}",
            dir.join(&tmp_name).display(),
            std::io::Error::last_os_error()
        ));
    }

    let write_res = (|| -> std::io::Result<()> {
        let mut guard = OwnedFd(tmp_fd);
        if unsafe { libc::fchmod(guard.0, 0o600 as libc::mode_t) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut written = 0usize;
        while written < contents.len() {
            let n = unsafe {
                libc::write(
                    guard.0,
                    contents[written..].as_ptr().cast(),
                    contents.len() - written,
                )
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "write returned 0 bytes",
                ));
            }
            written += n as usize;
        }
        if unsafe { libc::fsync(guard.0) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let fd = guard.0;
        guard.0 = -1;
        if unsafe { libc::close(fd) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if unsafe { libc::renameat(dir_fd.0, c_tmp.as_ptr(), dir_fd.0, c_dst.as_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let _ = unsafe { libc::fsync(dir_fd.0) };
        Ok(())
    })();

    if let Err(e) = write_res {
        unsafe { libc::unlinkat(dir_fd.0, c_tmp.as_ptr(), 0) };
        return Err(format!("{}: {e}", dir.join(file_name).display()));
    }
    Ok(())
}

#[cfg(unix)]
fn read_theme_file_nofollow(dir: &Path, file_name: &str) -> Result<String, String> {
    let dir_fd = open_dir_nofollow(dir)?;
    read_theme_file_nofollow_at(dir_fd.0, &dir.join(file_name), file_name)
}

#[cfg(unix)]
fn read_theme_file_nofollow_at(
    dir_fd: libc::c_int,
    display_path: &Path,
    file_name: &str,
) -> Result<String, String> {
    use std::ffi::CString;
    use std::io::Read;
    use std::os::unix::io::FromRawFd;

    let c_name = CString::new(file_name.as_bytes()).map_err(|_| "invalid theme file name".to_owned())?;
    let fd = unsafe {
        libc::openat(
            dir_fd,
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(format!(
            "{}: {}",
            display_path.display(),
            std::io::Error::last_os_error()
        ));
    }
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", display_path.display()));
    }
    if meta.len() > MAX_THEME_FILE_BYTES as u64 {
        return Err("theme file exceeds size limit".into());
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.by_ref()
        .take((MAX_THEME_FILE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() > MAX_THEME_FILE_BYTES {
        return Err("theme file exceeds size limit".into());
    }
    String::from_utf8(buf).map_err(|e| e.to_string())
}

#[cfg(not(unix))]
fn write_theme_file_atomic(_dir: &Path, _file_name: &str, _contents: &[u8]) -> Result<(), String> {
    Err("saving custom themes is not supported on this platform".into())
}

#[cfg(not(unix))]
fn read_theme_file_nofollow(dir: &Path, file_name: &str) -> Result<String, String> {
    std::fs::read_to_string(dir.join(file_name)).map_err(|e| e.to_string())
}

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct ThemeInfo {
    pub name: String,
    pub dark: bool,
    /// One of Thurm's own themes, rather than from the bundled collection.
    pub own: bool,
}

/// Built-in themes (Thurm's own, then the collection), plus valid custom themes from `themes/`.
pub fn theme_list() -> Vec<ThemeInfo> {
    let custom = custom_themes_in(&crate::paths::themes_dir());
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for t in custom {
        let key = t.name.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(ThemeInfo {
                dark: t.is_dark(),
                own: false,
                name: t.name,
            });
        }
    }
    for n in builtin_theme_names() {
        if let Some(t) = builtin_theme(&n) {
            let key = t.name.to_ascii_lowercase();
            if seen.insert(key) {
                out.push(ThemeInfo {
                    dark: t.is_dark(),
                    own: is_own_theme(&t.name),
                    name: t.name,
                });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    #[test]
    fn every_collection_theme_parses() {
        assert!(collection::THEMES.len() > 500);
        for (name, text) in collection::THEMES {
            let t = Theme::parse_collection(name, text).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(&t.name, name);
        }
    }

    #[test]
    fn lookup_by_name() {
        let t = builtin_theme("catppuccin mocha").expect("collection theme, any case");
        assert_eq!(
            (t.name.as_str(), t.background, t.palette[1]),
            ("Catppuccin Mocha", 0x1e1e2e, 0xf38ba8)
        );
        assert_eq!(t.cursor, 0xf5e0dc);
        // Own themes win and keep their names.
        assert_eq!(
            builtin_theme("catppuccin-mocha").unwrap().name,
            "catppuccin-mocha"
        );
        assert!(is_own_theme("thurm") && !is_own_theme("Dracula+"));
        assert!(builtin_theme("no such theme").is_none());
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

    #[test]
    fn themes_classified() {
        let list = theme_list();
        let dark = |n: &str| list.iter().find(|t| t.name == n).unwrap().dark;
        assert!(dark("thurm") && dark("catppuccin-mocha") && dark("solarized-dark"));
        assert!(!dark("thurm-light") && !dark("catppuccin-latte"));
    }

    #[test]
    fn colors() {
        assert_eq!(parse_color("#ff8800"), Some(0xff8800));
        assert_eq!(parse_color("0x0a0b0c"), Some(0x0a0b0c));
        assert_eq!(parse_color("#fff"), Some(0xffffff));
        assert_eq!(parse_color("nope"), None);
    }

    #[test]
    fn custom_theme_name_validation_rejects_traversal_and_bad_chars() {
        for ok in [
            "my-theme",
            "Ocean Blue 2",
            "catppuccin_custom.v1",
            "a",
            &"x".repeat(MAX_CUSTOM_THEME_NAME_LEN),
        ] {
            assert!(validate_custom_theme_name(ok).is_ok(), "expected ok: {ok:?}");
        }
        let too_long = "x".repeat(MAX_CUSTOM_THEME_NAME_LEN + 1);
        for bad in [
            "",
            "   ",
            " leading",
            "trailing ",
            ".hidden",
            "trailing.",
            "..",
            "../evil",
            "a/../b",
            "foo..bar",
            "/etc/passwd",
            "sub/theme",
            "sub\\theme",
            "bad\0name",
            "bad\nname",
            "theme!",
            &too_long,
        ] {
            assert!(validate_custom_theme_name(bad).is_err(), "expected err: {bad:?}");
        }
    }

    #[test]
    fn save_and_load_custom_theme_atomically_and_reject_symlinks() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("thurm-custom-theme-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let themes_dir = dir.join("themes");

        let mut theme = builtin_theme("thurm").unwrap();
        theme.name = "My Custom Theme".into();
        theme.background = 0x112233;
        theme.foreground = 0xddeeff;
        theme.palette[1] = 0xaa3344;

        let saved_path = save_custom_theme_in(&themes_dir, &theme).unwrap();
        assert_eq!(saved_path, themes_dir.join("My Custom Theme.toml"));
        assert!(saved_path.is_file());

        let dir_mode = std::fs::metadata(&themes_dir).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(&saved_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);

        let loaded = load_custom_theme_in(&themes_dir, "My Custom Theme").unwrap();
        assert_eq!(loaded.name, "My Custom Theme");
        assert_eq!(loaded.background, 0x112233);
        assert_eq!(loaded.foreground, 0xddeeff);
        assert_eq!(loaded.palette[1], 0xaa3344);

        let listed = custom_themes_in(&themes_dir);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "My Custom Theme");

        // Reject path traversal when saving.
        let mut evil = theme.clone();
        evil.name = "../evil".into();
        assert!(save_custom_theme_in(&themes_dir, &evil).is_err());
        assert!(!dir.join("evil.toml").exists());

        // Reject symlink target in load_custom_theme_in and custom_themes_in.
        let outside = dir.join("outside.toml");
        std::fs::write(&outside, format_theme_toml(&theme).unwrap()).unwrap();
        let sym_path = themes_dir.join("symlinked.toml");
        std::os::unix::fs::symlink(&outside, &sym_path).unwrap();
        assert!(load_custom_theme_in(&themes_dir, "symlinked").is_err());
        assert!(
            custom_themes_in(&themes_dir)
                .iter()
                .all(|t| t.name != "symlinked")
        );

        // Reject symlinked themes directory across save, load, and listing.
        let sym_dir = dir.join("sym_themes");
        std::os::unix::fs::symlink(&themes_dir, &sym_dir).unwrap();
        assert!(save_custom_theme_in(&sym_dir, &theme).is_err());
        assert!(load_custom_theme_in(&sym_dir, "My Custom Theme").is_err());
        assert!(custom_themes_in(&sym_dir).is_empty());

        // Reject FIFO (named pipe) without blocking.
        let fifo_path = themes_dir.join("fifo-theme.toml");
        let c_fifo = std::ffi::CString::new(fifo_path.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        assert!(load_custom_theme_in(&themes_dir, "fifo-theme").is_err());
        assert!(
            custom_themes_in(&themes_dir)
                .iter()
                .all(|t| t.name != "fifo-theme")
        );
        let _ = std::fs::remove_file(&fifo_path);

        // Enforce MAX_CUSTOM_THEMES cap.
        let cap_dir = dir.join("capped_themes");
        std::fs::create_dir_all(&cap_dir).unwrap();
        let sample_toml = format_theme_toml(&theme).unwrap();
        for i in 0..(MAX_CUSTOM_THEMES + 10) {
            std::fs::write(cap_dir.join(format!("theme-{i:04}.toml")), &sample_toml).unwrap();
        }
        assert_eq!(custom_themes_in(&cap_dir).len(), MAX_CUSTOM_THEMES);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
