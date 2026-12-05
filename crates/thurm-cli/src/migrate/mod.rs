pub mod normalize;
pub mod parsers;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, ValueEnum};
use serde::Serialize;

pub const MAX_CONFIG_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum FromTool {
    Auto,
    Ghostty,
    Alacritty,
    Kitty,
    Tmux,
    Wezterm,
    Iterm2,
    Zellij,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tool {
    Ghostty,
    Alacritty,
    Kitty,
    WezTerm,
    ITerm2,
    Zellij,
    Tmux,
}

impl Tool {
    pub const ALL_PRIORITY: [Tool; 7] = [
        Tool::Ghostty,
        Tool::Alacritty,
        Tool::Kitty,
        Tool::WezTerm,
        Tool::ITerm2,
        Tool::Zellij,
        Tool::Tmux,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Tool::Ghostty => "ghostty",
            Tool::Alacritty => "alacritty",
            Tool::Kitty => "kitty",
            Tool::WezTerm => "wezterm",
            Tool::ITerm2 => "iterm2",
            Tool::Zellij => "zellij",
            Tool::Tmux => "tmux",
        }
    }
}

impl FromTool {
    fn as_tool(self) -> Option<Tool> {
        match self {
            FromTool::Auto => None,
            FromTool::Ghostty => Some(Tool::Ghostty),
            FromTool::Alacritty => Some(Tool::Alacritty),
            FromTool::Kitty => Some(Tool::Kitty),
            FromTool::Tmux => Some(Tool::Tmux),
            FromTool::Wezterm => Some(Tool::WezTerm),
            FromTool::Iterm2 => Some(Tool::ITerm2),
            FromTool::Zellij => Some(Tool::Zellij),
        }
    }
}

#[derive(Args, Debug)]
pub struct MigrateArgs {
    /// External terminal or multiplexer to migrate from (default: auto-detect all).
    #[arg(long, value_enum, default_value = "auto")]
    pub from: FromTool,
    /// Explicit path to a source config file.
    #[arg(long, value_name = "FILE")]
    pub path: Option<PathBuf>,
    /// Target Thurm config.toml path (default: ~/.config/thurm/config.toml).
    #[arg(long, value_name = "FILE")]
    pub output: Option<PathBuf>,
    /// Write migrated settings to config.toml (default is dry-run preview).
    #[arg(long, conflicts_with = "dry_run")]
    pub apply: bool,
    /// Preview migration without modifying config.toml (default).
    #[arg(long)]
    pub dry_run: bool,
    /// Overwrite existing explicit settings and keybindings in config.toml.
    #[arg(long)]
    pub overwrite: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceReport {
    pub tool: Tool,
    pub path: String,
    pub mapped_settings: usize,
    pub mapped_keybindings: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SettingReport {
    pub key: String,
    pub value: serde_json::Value,
    pub tool: Tool,
    pub source_path: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct KeybindingReport {
    pub chord: String,
    pub action: String,
    pub tool: Tool,
    pub source_path: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConflictReport {
    pub kind: String,
    pub key: String,
    pub existing_value: serde_json::Value,
    pub incoming_value: serde_json::Value,
    pub tool: Tool,
    pub source_path: String,
    pub resolution: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MigrationReport {
    pub applied: bool,
    pub dry_run: bool,
    pub overwrite: bool,
    pub output_path: String,
    pub sources: Vec<SourceReport>,
    pub settings: Vec<SettingReport>,
    pub keybindings: Vec<KeybindingReport>,
    pub conflicts: Vec<ConflictReport>,
    pub warnings: Vec<String>,
}

pub fn run(args: MigrateArgs, json: bool) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let report = execute_migration(&args)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_human_report(&report);
    }
    Ok(ExitCode::SUCCESS)
}

pub fn execute_migration(args: &MigrateArgs) -> Result<MigrationReport, String> {
    let home = dirs::home_dir();
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    execute_migration_with_dirs(args, home.as_deref(), xdg.as_deref())
}

pub fn execute_migration_with_dirs(
    args: &MigrateArgs,
    home: Option<&Path>,
    xdg: Option<&Path>,
) -> Result<MigrationReport, String> {
    let output_path = args
        .output
        .clone()
        .unwrap_or_else(thurm_config::config_path);
    if output_path.as_os_str().is_empty() || output_path.file_name().is_none_or(|n| n.is_empty()) {
        return Err("invalid --output path: must name a config file".to_owned());
    }
    let mut warnings = Vec::new();
    let explicit_mode = args.path.is_some();

    let candidates: Vec<(Tool, PathBuf)> = if let Some(path) = &args.path {
        let tool = match args.from.as_tool() {
            Some(t) => t,
            None => infer_tool_from_path(path).ok_or_else(|| {
                format!(
                    "cannot infer tool from {}; pass --from <ghostty|alacritty|kitty|tmux|wezterm|iterm2|zellij>",
                    path.display()
                )
            })?,
        };
        vec![(tool, path.clone())]
    } else if let Some(tool) = args.from.as_tool() {
        let found: Vec<(Tool, PathBuf)> = default_paths_for_in(tool, home, xdg)
            .into_iter()
            .filter(|p| path_exists_non_missing(p))
            .map(|p| (tool, p))
            .collect();
        if found.is_empty() {
            return Err(format!("no {} configuration file found", tool.name()));
        }
        found
    } else {
        let mut list = Vec::new();
        for tool in Tool::ALL_PRIORITY {
            for p in default_paths_for_in(tool, home, xdg) {
                if path_exists_non_missing(&p) {
                    list.push((tool, p));
                }
            }
        }
        list
    };

    let mut sources = Vec::new();
    let mut conflicts = Vec::new();
    let mut merged_settings: BTreeMap<String, (toml::Value, Tool, String)> = BTreeMap::new();
    let mut merged_keybindings: BTreeMap<String, (String, Tool, String)> = BTreeMap::new();

    for (tool, path) in candidates {
        let bytes = match read_bounded_bytes(&path, true) {
            Ok(b) => b,
            Err(e) if !explicit_mode => {
                warnings.push(format!("{}: skipped ({e})", path.display()));
                continue;
            }
            Err(e) => return Err(e),
        };
        let path_str = path.display().to_string();
        let parsed = match parsers::parse_source(tool, &bytes, Some(&path_str)) {
            Ok(p) => p,
            Err(e) if !explicit_mode => {
                warnings.push(format!("{}: parse error ({e})", path.display()));
                continue;
            }
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        for w in parsed.warnings {
            if !warnings.contains(&w) {
                warnings.push(w);
            }
        }
        sources.push(SourceReport {
            tool,
            path: path_str.clone(),
            mapped_settings: parsed.settings.len(),
            mapped_keybindings: parsed.keybindings.len(),
        });

        for (key, val) in parsed.settings {
            if let Some((prev_val, _prev_tool, _prev_path)) = merged_settings.get(&key) {
                if !toml_values_eq(prev_val, &val) {
                    conflicts.push(ConflictReport {
                        kind: "source".to_owned(),
                        key,
                        existing_value: toml_to_json(prev_val),
                        incoming_value: toml_to_json(&val),
                        tool,
                        source_path: path_str.clone(),
                        resolution: "skipped_source".to_owned(),
                    });
                }
            } else {
                merged_settings.insert(key, (val, tool, path_str.clone()));
            }
        }

        for (chord, action) in parsed.keybindings {
            if let Some((prev_action, _prev_tool, _prev_path)) = merged_keybindings.get(&chord) {
                if prev_action != &action {
                    conflicts.push(ConflictReport {
                        kind: "source".to_owned(),
                        key: format!("keybindings.{chord}"),
                        existing_value: serde_json::Value::String(prev_action.clone()),
                        incoming_value: serde_json::Value::String(action),
                        tool,
                        source_path: path_str.clone(),
                        resolution: "skipped_source".to_owned(),
                    });
                }
            } else {
                merged_keybindings.insert(chord, (action, tool, path_str.clone()));
            }
        }
    }

    let existing_text = read_existing_target(&output_path)?.unwrap_or_default();
    let mut doc: toml_edit::DocumentMut = existing_text
        .parse()
        .map_err(|e| format!("{}: invalid existing TOML: {e}", output_path.display()))?;

    let is_brand_new = existing_text.trim().is_empty();
    if is_brand_new && doc.get("config_version").is_none() {
        let default_ver = thurm_config::Config::parse(thurm_config::DEFAULT_CONFIG_TOML)
            .map(|c| c.config_version)
            .unwrap_or(9);
        doc.insert("config_version", toml_edit::value(default_ver as i64));
    }

    let apply_requested = args.apply && !args.dry_run;
    let overwrite_resolution = if apply_requested {
        "overwritten"
    } else {
        "would_overwrite"
    };
    let mut settings_report = Vec::with_capacity(merged_settings.len());
    let mut keybindings_report = Vec::with_capacity(merged_keybindings.len());
    let mut any_writes = false;

    for (key, (val, tool, source_path)) in &merged_settings {
        let status = match lookup_toml_value(&doc, key) {
            Some(existing_val) => {
                if toml_values_eq(&existing_val, val) {
                    "unchanged".to_owned()
                } else if args.overwrite {
                    set_toml_value(&mut doc, key, val)?;
                    any_writes = true;
                    conflicts.push(ConflictReport {
                        kind: "existing".to_owned(),
                        key: key.clone(),
                        existing_value: toml_to_json(&existing_val),
                        incoming_value: toml_to_json(val),
                        tool: *tool,
                        source_path: source_path.clone(),
                        resolution: overwrite_resolution.to_owned(),
                    });
                    if apply_requested {
                        "conflict_overwritten".to_owned()
                    } else {
                        "would_overwrite".to_owned()
                    }
                } else {
                    conflicts.push(ConflictReport {
                        kind: "existing".to_owned(),
                        key: key.clone(),
                        existing_value: toml_to_json(&existing_val),
                        incoming_value: toml_to_json(val),
                        tool: *tool,
                        source_path: source_path.clone(),
                        resolution: "kept_existing".to_owned(),
                    });
                    "conflict_kept".to_owned()
                }
            }
            None => {
                set_toml_value(&mut doc, key, val)?;
                any_writes = true;
                if apply_requested {
                    "applied".to_owned()
                } else {
                    "pending".to_owned()
                }
            }
        };
        settings_report.push(SettingReport {
            key: key.clone(),
            value: toml_to_json(val),
            tool: *tool,
            source_path: source_path.clone(),
            status,
        });
    }

    for (chord, (action, tool, source_path)) in &merged_keybindings {
        let status = match lookup_keybinding(&doc, chord) {
            Some(existing_action) => {
                if existing_action == *action {
                    "unchanged".to_owned()
                } else if args.overwrite {
                    set_keybinding(&mut doc, chord, action)?;
                    any_writes = true;
                    conflicts.push(ConflictReport {
                        kind: "existing".to_owned(),
                        key: format!("keybindings.{chord}"),
                        existing_value: serde_json::Value::String(existing_action),
                        incoming_value: serde_json::Value::String(action.clone()),
                        tool: *tool,
                        source_path: source_path.clone(),
                        resolution: overwrite_resolution.to_owned(),
                    });
                    if apply_requested {
                        "conflict_overwritten".to_owned()
                    } else {
                        "would_overwrite".to_owned()
                    }
                } else {
                    conflicts.push(ConflictReport {
                        kind: "existing".to_owned(),
                        key: format!("keybindings.{chord}"),
                        existing_value: serde_json::Value::String(existing_action),
                        incoming_value: serde_json::Value::String(action.clone()),
                        tool: *tool,
                        source_path: source_path.clone(),
                        resolution: "kept_existing".to_owned(),
                    });
                    "conflict_kept".to_owned()
                }
            }
            None => {
                set_keybinding(&mut doc, chord, action)?;
                any_writes = true;
                if apply_requested {
                    "applied".to_owned()
                } else {
                    "pending".to_owned()
                }
            }
        };
        keybindings_report.push(KeybindingReport {
            chord: chord.clone(),
            action: action.clone(),
            tool: *tool,
            source_path: source_path.clone(),
            status,
        });
    }

    let applied = if any_writes {
        let new_text = doc.to_string();
        validate_config_edit(&existing_text, &new_text)?;
        if apply_requested {
            atomic_write_config(&output_path, &new_text)?;
            true
        } else {
            false
        }
    } else {
        false
    };

    Ok(MigrationReport {
        applied,
        dry_run: !apply_requested,
        overwrite: args.overwrite,
        output_path: output_path.display().to_string(),
        sources,
        settings: settings_report,
        keybindings: keybindings_report,
        conflicts,
        warnings,
    })
}

pub fn infer_tool_from_path(path: &Path) -> Option<Tool> {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let parent_name = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    if file_name == "alacritty.toml" || file_name == ".alacritty.toml" {
        return Some(Tool::Alacritty);
    }
    if file_name == "kitty.conf" {
        return Some(Tool::Kitty);
    }
    if file_name == "wezterm.lua" || file_name == ".wezterm.lua" {
        return Some(Tool::WezTerm);
    }
    if file_name == "tmux.conf" || file_name == ".tmux.conf" {
        return Some(Tool::Tmux);
    }
    if file_name == "config.kdl"
        || (file_name.ends_with(".kdl")
            && (file_name.contains("zellij") || parent_name == "zellij"))
    {
        return Some(Tool::Zellij);
    }
    if file_name == "com.googlecode.iterm2.plist"
        || file_name.ends_with(".itermcolors")
        || (file_name.ends_with(".plist") && file_name.contains("iterm"))
        || (file_name.ends_with(".json") && parent_name == "dynamicprofiles")
    {
        return Some(Tool::ITerm2);
    }
    if (file_name == "config" && parent_name.contains("ghostty"))
        || file_name == "ghostty.conf"
        || file_name == "ghostty.config"
    {
        return Some(Tool::Ghostty);
    }
    None
}

fn default_paths_for_in(tool: Tool, home: Option<&Path>, xdg: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let dot_config = home.map(|h| h.join(".config"));

    let push_xdg = |out: &mut Vec<PathBuf>, rel: &str| {
        if let Some(x) = xdg {
            out.push(x.join(rel));
        }
        if let Some(dc) = &dot_config {
            out.push(dc.join(rel));
        }
    };

    match tool {
        Tool::Ghostty => {
            push_xdg(&mut candidates, "ghostty/config");
            if let Some(h) = home {
                candidates.push(h.join("Library/Application Support/com.mitchellh.ghostty/config"));
            }
        }
        Tool::Alacritty => {
            push_xdg(&mut candidates, "alacritty/alacritty.toml");
            if let Some(h) = home {
                candidates.push(h.join(".alacritty.toml"));
            }
        }
        Tool::Kitty => {
            push_xdg(&mut candidates, "kitty/kitty.conf");
        }
        Tool::Tmux => {
            if let Some(h) = home {
                candidates.push(h.join(".tmux.conf"));
            }
            push_xdg(&mut candidates, "tmux/tmux.conf");
        }
        Tool::WezTerm => {
            if let Some(h) = home {
                candidates.push(h.join(".wezterm.lua"));
            }
            push_xdg(&mut candidates, "wezterm/wezterm.lua");
        }
        Tool::ITerm2 => {
            if let Some(h) = home {
                candidates.push(h.join("Library/Preferences/com.googlecode.iterm2.plist"));
                let dyn_dir = h.join("Library/Application Support/iTerm2/DynamicProfiles");
                if let Ok(entries) = std::fs::read_dir(dyn_dir) {
                    let mut json_files: Vec<PathBuf> = entries
                        .flatten()
                        .take(256)
                        .map(|e| e.path())
                        .filter(|p| p.extension().is_some_and(|e| e == "json"))
                        .collect();
                    json_files.sort();
                    json_files.truncate(16);
                    candidates.extend(json_files);
                }
            }
        }
        Tool::Zellij => {
            push_xdg(&mut candidates, "zellij/config.kdl");
        }
    }

    let mut seen = BTreeSet::new();
    candidates
        .into_iter()
        .filter(|p| seen.insert(p.clone()))
        .collect()
}

fn path_exists_non_missing(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Reads at most [`MAX_CONFIG_BYTES`] from a regular file. When `follow_symlinks` is false,
/// `O_NOFOLLOW` is enforced on the final path component.
pub fn read_bounded_bytes(path: &Path, follow_symlinks: bool) -> Result<Vec<u8>, String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut flags = libc::O_NONBLOCK | libc::O_CLOEXEC;
        if !follow_symlinks {
            flags |= libc::O_NOFOLLOW;
        }
        opts.custom_flags(flags);
    }
    let mut file = opts.open(path).map_err(|e| {
        #[cfg(unix)]
        if !follow_symlinks && e.raw_os_error() == Some(libc::ELOOP) {
            return format!("{}: refusing to follow symlink", path.display());
        }
        format!("{}: {e}", path.display())
    })?;
    let meta = file
        .metadata()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    if meta.len() > MAX_CONFIG_BYTES as u64 {
        return Err(format!(
            "{}: file exceeds maximum supported size of {} KiB",
            path.display(),
            MAX_CONFIG_BYTES / 1024
        ));
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(MAX_CONFIG_BYTES));
    Read::take(&mut file, MAX_CONFIG_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if buf.len() > MAX_CONFIG_BYTES {
        return Err(format!(
            "{}: file exceeds maximum supported size of {} KiB",
            path.display(),
            MAX_CONFIG_BYTES / 1024
        ));
    }
    Ok(buf)
}

fn read_existing_target(path: &Path) -> Result<Option<String>, String> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
        Ok(meta) => {
            if !meta.file_type().is_file() {
                return Err(format!(
                    "{}: target is a symlink or non-regular file",
                    path.display()
                ));
            }
        }
    }
    let bytes = read_bounded_bytes(path, false)?;
    let text = String::from_utf8(bytes)
        .map_err(|_| format!("{}: existing config is not valid UTF-8", path.display()))?;
    Ok(Some(text))
}

fn validate_config_edit(before: &str, after: &str) -> Result<(), String> {
    let (_, new_warnings) = thurm_config::Config::parse_with_warnings(after)?;
    let old_warnings = thurm_config::Config::parse_with_warnings(before)
        .map(|(_, w)| w)
        .unwrap_or_default();
    if let Some(w) = new_warnings.into_iter().find(|w| !old_warnings.contains(w)) {
        return Err(format!("generated invalid Thurm config: {w}"));
    }
    Ok(())
}

/// Writes `after` to an exclusive `0o600` `O_NOFOLLOW` temp file in the same directory,
/// `sync_all()`s, atomically renames over `path`, and best-effort syncs the parent directory.
fn atomic_write_config(path: &Path, after: &str) -> Result<(), String> {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && !meta.file_type().is_file()
    {
        return Err(format!(
            "{}: refusing to overwrite symlink or non-regular file",
            path.display()
        ));
    }

    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(parent)
            .map_err(|e| format!("{}: {e}", parent.display()))?;
    }

    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| format!("{}: invalid target file name", path.display()))?;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let (mut file, tmp) = {
        let mut opened = None;
        for _ in 0..16 {
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let candidate =
                path.with_file_name(format!(".{name}.migrate.tmp{}-{seq}", std::process::id()));
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
            }
            match opts.open(&candidate) {
                Ok(f) => {
                    opened = Some((f, candidate));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("{}: {e}", candidate.display())),
            }
        }
        opened.ok_or_else(|| format!("{}: failed to allocate temp file", path.display()))?
    };

    let write_res = (|| -> std::io::Result<()> {
        file.write_all(after.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{}: {e}", tmp.display()));
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{}: {e}", path.display()));
    }
    if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty())
        && let Ok(d) = std::fs::File::open(dir)
    {
        let _ = d.sync_all();
    }
    Ok(())
}

// --- TOML-edit inspection & mutation helpers ---

fn insert_preserving_decor(
    table: &mut dyn toml_edit::TableLike,
    key: &str,
    edit_val: toml_edit::Value,
) {
    match table.get_mut(key).and_then(toml_edit::Item::as_value_mut) {
        Some(existing) => {
            let decor = existing.decor().clone();
            *existing = edit_val;
            *existing.decor_mut() = decor;
        }
        None => {
            table.insert(key, toml_edit::Item::Value(edit_val));
        }
    }
}

fn lookup_toml_value(doc: &toml_edit::DocumentMut, dotted_key: &str) -> Option<toml::Value> {
    if let Some(env_key) = dotted_key.strip_prefix("terminal.env.") {
        return doc
            .get("terminal")
            .and_then(toml_edit::Item::as_table_like)
            .and_then(|t| t.get("env"))
            .and_then(toml_edit::Item::as_table_like)
            .and_then(|t| t.get(env_key))
            .and_then(toml_edit_item_to_toml);
    }
    let parts: Vec<&str> = dotted_key.split('.').collect();
    if parts.len() < 2 {
        return None;
    }
    let mut table: &dyn toml_edit::TableLike = doc.as_table();
    for seg in &parts[..parts.len() - 1] {
        table = table.get(seg)?.as_table_like()?;
    }
    let item = table.get(parts[parts.len() - 1])?;
    toml_edit_item_to_toml(item)
}

fn set_toml_value(
    doc: &mut toml_edit::DocumentMut,
    dotted_key: &str,
    val: &toml::Value,
) -> Result<(), String> {
    if let Some(env_key) = dotted_key.strip_prefix("terminal.env.") {
        let term_entry = doc.entry("terminal").or_insert_with(toml_edit::table);
        if let Some(t) = term_entry.as_table_mut()
            && t.is_empty()
        {
            t.set_implicit(true);
        }
        let term_table = term_entry
            .as_table_like_mut()
            .ok_or("[terminal] is not a table")?;
        let env_entry = term_table.entry("env").or_insert_with(toml_edit::table);
        if let Some(t) = env_entry.as_table_mut() {
            t.set_implicit(false);
        }
        let env_table = env_entry
            .as_table_like_mut()
            .ok_or("[terminal.env] is not a table")?;
        let edit_val = toml_to_edit_value(val)?;
        insert_preserving_decor(env_table, env_key, edit_val);
        return Ok(());
    }
    let parts: Vec<&str> = dotted_key.split('.').collect();
    if parts.len() < 2 {
        return Err(format!("invalid key {dotted_key:?}"));
    }
    let mut table: &mut dyn toml_edit::TableLike = doc.as_table_mut();
    for seg in &parts[..parts.len() - 1] {
        let entry = table.entry(seg).or_insert_with(toml_edit::table);
        if let Some(t) = entry.as_table_mut() {
            t.set_implicit(false);
        }
        table = entry
            .as_table_like_mut()
            .ok_or_else(|| format!("[{seg}] is not a table"))?;
    }
    let leaf = parts[parts.len() - 1];
    let edit_val = toml_to_edit_value(val)?;
    insert_preserving_decor(table, leaf, edit_val);
    Ok(())
}

fn lookup_keybinding(doc: &toml_edit::DocumentMut, chord: &str) -> Option<String> {
    doc.get("keybindings")
        .and_then(toml_edit::Item::as_table_like)
        .and_then(|t| t.get(chord))
        .and_then(toml_edit::Item::as_str)
        .map(str::to_owned)
}

fn set_keybinding(
    doc: &mut toml_edit::DocumentMut,
    chord: &str,
    action: &str,
) -> Result<(), String> {
    let entry = doc.entry("keybindings").or_insert_with(toml_edit::table);
    if let Some(t) = entry.as_table_mut() {
        t.set_implicit(false);
    }
    let table = entry
        .as_table_like_mut()
        .ok_or("[keybindings] is not a table")?;
    let val = toml_edit::Value::from(action);
    insert_preserving_decor(table, chord, val);
    Ok(())
}

fn toml_edit_item_to_toml(item: &toml_edit::Item) -> Option<toml::Value> {
    let val = item.as_value()?;
    toml_edit_value_to_toml(val)
}

fn toml_edit_value_to_toml(val: &toml_edit::Value) -> Option<toml::Value> {
    match val {
        toml_edit::Value::String(s) => Some(toml::Value::String(s.value().clone())),
        toml_edit::Value::Integer(i) => Some(toml::Value::Integer(*i.value())),
        toml_edit::Value::Float(f) => Some(toml::Value::Float(*f.value())),
        toml_edit::Value::Boolean(b) => Some(toml::Value::Boolean(*b.value())),
        toml_edit::Value::Array(arr) => {
            let items: Option<Vec<toml::Value>> = arr.iter().map(toml_edit_value_to_toml).collect();
            items.map(toml::Value::Array)
        }
        toml_edit::Value::InlineTable(tbl) => {
            let mut map = toml::map::Map::new();
            for (k, v) in tbl.iter() {
                map.insert(k.to_owned(), toml_edit_value_to_toml(v)?);
            }
            Some(toml::Value::Table(map))
        }
        toml_edit::Value::Datetime(_) => None,
    }
}

fn toml_to_edit_value(val: &toml::Value) -> Result<toml_edit::Value, String> {
    match val {
        toml::Value::String(s) => Ok(toml_edit::Value::from(s.as_str())),
        toml::Value::Integer(i) => Ok(toml_edit::Value::from(*i)),
        toml::Value::Float(f) => Ok(toml_edit::Value::from(*f)),
        toml::Value::Boolean(b) => Ok(toml_edit::Value::from(*b)),
        toml::Value::Array(arr) => {
            let mut out = toml_edit::Array::new();
            for item in arr {
                out.push_formatted(toml_to_edit_value(item)?);
            }
            Ok(toml_edit::Value::Array(out))
        }
        _ => Err("unsupported TOML value type".to_owned()),
    }
}

fn toml_values_eq(a: &toml::Value, b: &toml::Value) -> bool {
    match (a, b) {
        (toml::Value::Float(fa), toml::Value::Integer(ib)) => (*fa - (*ib as f64)).abs() < 1e-9,
        (toml::Value::Integer(ia), toml::Value::Float(fb)) => ((*ia as f64) - *fb).abs() < 1e-9,
        (toml::Value::Float(fa), toml::Value::Float(fb)) => (fa - fb).abs() < 1e-9,
        _ => a == b,
    }
}

fn toml_to_json(val: &toml::Value) -> serde_json::Value {
    match val {
        toml::Value::String(s) => serde_json::Value::String(s.clone()),
        toml::Value::Integer(i) => serde_json::Value::Number((*i).into()),
        toml::Value::Float(f) => serde_json::Number::from_f64(*f)
            .map_or(serde_json::Value::Null, serde_json::Value::Number),
        toml::Value::Boolean(b) => serde_json::Value::Bool(*b),
        toml::Value::Array(arr) => serde_json::Value::Array(arr.iter().map(toml_to_json).collect()),
        toml::Value::Table(tbl) => {
            let mut map = serde_json::Map::new();
            for (k, v) in tbl {
                map.insert(k.clone(), toml_to_json(v));
            }
            serde_json::Value::Object(map)
        }
        toml::Value::Datetime(d) => serde_json::Value::String(d.to_string()),
    }
}

fn print_human_report(report: &MigrationReport) {
    if report.sources.is_empty() {
        println!("no external terminal or multiplexer configs detected");
        for w in &report.warnings {
            println!("warning: {w}");
        }
        return;
    }

    println!("Detected sources:");
    for s in &report.sources {
        println!(
            "  - {}: {} ({} settings, {} keybindings)",
            s.tool.name(),
            s.path,
            s.mapped_settings,
            s.mapped_keybindings
        );
    }

    if !report.settings.is_empty() {
        println!("\nMapped settings ({}):", report.output_path);
        for s in &report.settings {
            println!(
                "  {} = {}  [{} from {}]",
                s.key,
                s.value,
                s.status,
                s.tool.name()
            );
        }
    }

    if !report.keybindings.is_empty() {
        println!("\nMapped keybindings:");
        for k in &report.keybindings {
            println!(
                "  \"{}\" = \"{}\"  [{} from {}]",
                k.chord,
                k.action,
                k.status,
                k.tool.name()
            );
        }
    }

    if !report.conflicts.is_empty() {
        println!("\nConflicts ({}):", report.conflicts.len());
        for c in &report.conflicts {
            println!(
                "  {} ({}): existing {} vs {} {} -> {}",
                c.key,
                c.kind,
                c.existing_value,
                c.tool.name(),
                c.incoming_value,
                c.resolution
            );
        }
    }

    if !report.warnings.is_empty() {
        println!("\nWarnings ({}):", report.warnings.len());
        for w in &report.warnings {
            println!("  ! {w}");
        }
    }

    if report.applied {
        println!("\nApplied changes to {}.", report.output_path);
    } else if report.dry_run {
        println!(
            "\nDry-run preview only. Re-run with --apply to write {}.",
            report.output_path
        );
    } else {
        println!("\nNo changes written to {}.", report.output_path);
    }
}
