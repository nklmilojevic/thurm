//! `thurm browser`: control native `WKWebView` browser preview surfaces (`open`, `navigate`,
//! `reload`, `close`, `list`, `screenshot`, `console`, `network`, `eval`, `click`, `wait`).

use std::fs::{File, OpenOptions};
use std::io::{IsTerminal, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Value, json};
use thurm_client::{Client, ClientError};
use thurm_proto::ext::{self, method};
use thurm_proto::{ENV_PANE_ID, PaneId, validate_browser_id, validate_browser_url};

use crate::ext as cli_ext;

/// Raw PNG payload cap (5 MiB) matching the app's `BrowserPaneView` limit.
pub const MAX_SCREENSHOT_PNG_BYTES: usize = 5 * 1024 * 1024;
/// Upper bound on base64-encoded PNG text before decoding (`ceil(5 MiB / 3) * 4` + slack).
const MAX_SCREENSHOT_BASE64_BYTES: usize = 7_000_000;
/// Maximum byte length of an `eval` script (64 KiB).
pub const MAX_EVAL_BYTES: usize = 65_536;
/// Maximum byte length of a CSS selector, wait text, or wait URL substring.
const MAX_SELECTOR_BYTES: usize = 4096;
/// Maximum timeout accepted by `click` and `wait` in milliseconds (2 minutes).
const MAX_TIMEOUT_MS: u64 = 120_000;

#[derive(Args, Debug)]
pub struct BrowserArgs {
    /// Target browser surface ID (optional; defaults to paired browser for --pane, else focused/sole browser).
    #[arg(long, global = true, value_name = "BROWSER_ID")]
    pub id: Option<String>,
    /// Paired/context terminal pane ID (defaults to `$THURM_PANE_ID` when not using `--remote`).
    #[arg(short, long, global = true, value_name = "PANE_ID")]
    pub pane: Option<PaneId>,
    #[command(subcommand)]
    pub action: BrowserCmd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum BrowserSplit {
    Right,
    Down,
    Left,
    Up,
}

impl BrowserSplit {
    fn as_str(self) -> &'static str {
        match self {
            BrowserSplit::Right => "right",
            BrowserSplit::Down => "down",
            BrowserSplit::Left => "left",
            BrowserSplit::Up => "up",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ConsoleLevel {
    All,
    Log,
    Info,
    Warn,
    Error,
    Debug,
}

impl ConsoleLevel {
    fn as_str(self) -> &'static str {
        match self {
            ConsoleLevel::All => "all",
            ConsoleLevel::Log => "log",
            ConsoleLevel::Info => "info",
            ConsoleLevel::Warn => "warn",
            ConsoleLevel::Error => "error",
            ConsoleLevel::Debug => "debug",
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum BrowserCmd {
    /// Open or focus a native WKWebView browser preview surface.
    Open {
        /// `http://` or `https://` URL to load.
        url: String,
        /// Split the paired/target pane (`right`, `down`, `left`, `up`).
        #[arg(long, value_enum, conflicts_with_all = ["float", "minimized", "frame", "tab"])]
        split: Option<BrowserSplit>,
        /// Float above the tab's splits.
        #[arg(long)]
        float: bool,
        /// Start minimized as a chip in the tab (implies floating).
        #[arg(long)]
        minimized: bool,
        /// Floating frame as `X,Y,W,H` fractions of the tab area (`0..=1`, `W>0, H>0`).
        #[arg(long, value_name = "X,Y,W,H", value_parser = crate::parse_frame)]
        frame: Option<[f64; 4]>,
        /// Open in a new tab instead of splitting or floating.
        #[arg(long, conflicts_with_all = ["float", "minimized", "frame"])]
        tab: bool,
        /// Keep focus where it is instead of focusing the browser surface.
        #[arg(long)]
        background: bool,
        /// Reuse an existing matching browser surface (`--id`, or same host & URL).
        #[arg(long)]
        reuse: bool,
        /// Hide the browser address bar and toolbar chrome.
        #[arg(long, conflicts_with = "show_address_bar")]
        hide_address_bar: bool,
        /// Show the browser address bar and toolbar chrome (overrides a reused surface).
        #[arg(long, conflicts_with = "hide_address_bar")]
        show_address_bar: bool,
    },
    /// Navigate an existing browser surface to a new `http://` or `https://` URL.
    #[command(alias = "go")]
    Navigate {
        /// `http://` or `https://` URL to load.
        url: String,
    },
    /// Reload a browser surface.
    Reload {
        /// Bypass caches (`reloadFromOrigin`).
        #[arg(long)]
        hard: bool,
    },
    /// Close a browser surface.
    Close,
    /// List open browser surfaces.
    #[command(alias = "ls")]
    List,
    /// Capture a PNG screenshot of a browser surface (viewport or CSS selector).
    Screenshot {
        /// Crop around the first element matching this CSS selector.
        #[arg(long, value_name = "CSS")]
        selector: Option<String>,
        /// Capture the full scrollable page height (capped at 5 MiB PNG).
        #[arg(long)]
        full_page: bool,
        /// Output file path, or `-` to write raw PNG bytes to stdout.
        #[arg(short, long, value_name = "PATH")]
        output: Option<PathBuf>,
    },
    /// Inspect or clear captured console messages (`log`, `info`, `warn`, `error`, `debug`).
    Console {
        /// Filter by console level.
        #[arg(long, value_enum)]
        level: Option<ConsoleLevel>,
        /// Maximum number of recent entries to return (`1..=500`).
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=500))]
        limit: Option<u32>,
        /// Clear captured console entries after reading.
        #[arg(long)]
        clear: bool,
    },
    /// Inspect or clear captured `fetch` / `XHR` network entries.
    Network {
        /// Filter by HTTP status code or class (`200`, `4xx`, `5xx`, `error`).
        #[arg(long, value_name = "CODE")]
        status: Option<String>,
        /// Only show failed or `>= 400` requests.
        #[arg(long)]
        failed: bool,
        /// Maximum number of recent entries to return (`1..=500`).
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=500))]
        limit: Option<u32>,
        /// Clear captured network entries after reading.
        #[arg(long)]
        clear: bool,
    },
    /// Evaluate JavaScript in a browser surface (`-` reads up to 64 KiB from stdin).
    Eval {
        /// JavaScript source to evaluate, or `-` to read from stdin.
        #[arg(allow_hyphen_values = true, value_name = "JS")]
        script: String,
    },
    /// Click an element matching a CSS selector.
    Click {
        /// CSS selector to match and click.
        selector: String,
        /// Seconds to wait for the selector before failing (`0..=120`).
        #[arg(long, value_name = "SECS")]
        timeout: Option<f64>,
    },
    /// Wait for a selector, text, page load, or URL substring (exit code 124 on timeout).
    Wait {
        /// Wait until an element matching this CSS selector exists.
        #[arg(long, value_name = "CSS")]
        selector: Option<String>,
        /// With `--selector`, also require the element to be visible.
        #[arg(long, requires = "selector")]
        visible: bool,
        /// Wait until `document.body.innerText` contains `TEXT`.
        #[arg(long, value_name = "TEXT")]
        text: Option<String>,
        /// Wait until `document.readyState === "complete"` and navigation finishes.
        #[arg(long)]
        load: bool,
        /// Wait until the current URL contains `SUBSTR`.
        #[arg(long, value_name = "SUBSTR")]
        url: Option<String>,
        /// Give up after `SECS` seconds (`1..=120`, default 30). Exit code 124 on timeout.
        #[arg(short, long, value_name = "SECS")]
        timeout: Option<f64>,
    },
}

fn resolve_pane(explicit: Option<PaneId>) -> Option<PaneId> {
    explicit.or_else(|| {
        if crate::remote_mode() {
            None
        } else {
            std::env::var(ENV_PANE_ID).ok()?.parse::<PaneId>().ok()
        }
    })
}

fn validate_selector(selector: &str) -> Result<(), String> {
    if selector.is_empty() || selector.len() > MAX_SELECTOR_BYTES {
        return Err(format!(
            "selector must be 1..={MAX_SELECTOR_BYTES} bytes"
        ));
    }
    if selector.chars().any(char::is_control) {
        return Err("selector must not contain control characters".into());
    }
    Ok(())
}

fn validate_network_status(status: &str) -> Result<(), String> {
    if status.is_empty() || status.len() > 32 || status.chars().any(char::is_control) {
        return Err("invalid network status filter".into());
    }
    Ok(())
}

fn validate_open_placement(
    split: Option<BrowserSplit>,
    float: bool,
    minimized: bool,
    frame: Option<[f64; 4]>,
    tab: bool,
) -> Result<(), String> {
    if let Some([x, y, w, h]) = frame
        && ([x, y, w, h]
            .iter()
            .any(|v| !v.is_finite() || !(0.0..=1.0).contains(v))
            || w <= 0.0
            || h <= 0.0)
    {
        return Err("frame fractions must be finite in 0..=1 with width and height > 0".into());
    }
    if split.is_some() && (float || minimized || frame.is_some() || tab) {
        return Err("cannot combine --split with --float, --minimized, --frame, or --tab".into());
    }
    if tab && (float || minimized || frame.is_some()) {
        return Err("cannot combine --tab with --float, --minimized, or --frame".into());
    }
    Ok(())
}

fn secs_to_timeout_ms(secs: f64, min_ms: u64) -> Result<u64, String> {
    if !secs.is_finite() || (min_ms == 0 && secs < 0.0) || (min_ms > 0 && secs <= 0.0) {
        return Err(if min_ms == 0 {
            "timeout must be a finite non-negative number of seconds".into()
        } else {
            "timeout must be a finite positive number of seconds".into()
        });
    }
    let ms = (secs * 1000.0).round();
    let clamped = if !ms.is_finite() || ms > MAX_TIMEOUT_MS as f64 {
        MAX_TIMEOUT_MS
    } else {
        (ms as u64).clamp(min_ms, MAX_TIMEOUT_MS)
    };
    Ok(clamped)
}

fn read_eval_script<R: Read>(raw: &str, stdin: R) -> Result<String, String> {
    let script = if raw == "-" {
        let mut buf = Vec::new();
        stdin
            .take(MAX_EVAL_BYTES as u64 + 1)
            .read_to_end(&mut buf)
            .map_err(|e| format!("failed to read script from stdin: {e}"))?;
        if buf.len() > MAX_EVAL_BYTES {
            return Err(format!(
                "eval script on stdin exceeds {MAX_EVAL_BYTES} bytes (64 KiB)"
            ));
        }
        String::from_utf8(buf)
            .map_err(|_| "eval script on stdin must be valid UTF-8".to_owned())?
    } else {
        if raw.len() > MAX_EVAL_BYTES {
            return Err(format!(
                "eval script exceeds {MAX_EVAL_BYTES} bytes (64 KiB)"
            ));
        }
        raw.to_owned()
    };
    if script.is_empty() {
        return Err("eval script must not be empty".into());
    }
    Ok(script)
}

fn decode_screenshot_png(resp: &Value) -> Result<Vec<u8>, String> {
    let b64 = resp
        .get("png_base64")
        .and_then(Value::as_str)
        .ok_or("browser screenshot response missing \"png_base64\"")?;
    let trimmed = b64.trim();
    if trimmed.is_empty() {
        return Err("browser screenshot returned empty PNG data".into());
    }
    if trimmed.len() > MAX_SCREENSHOT_BASE64_BYTES {
        return Err(format!(
            "screenshot payload exceeds maximum allowed size ({MAX_SCREENSHOT_PNG_BYTES} bytes)"
        ));
    }
    let png = base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .map_err(|e| format!("invalid base64 screenshot data: {e}"))?;
    if png.len() > MAX_SCREENSHOT_PNG_BYTES {
        return Err(format!(
            "decoded PNG ({} bytes) exceeds 5 MiB limit ({MAX_SCREENSHOT_PNG_BYTES} bytes)",
            png.len()
        ));
    }
    Ok(png)
}

fn validate_output_path(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() || path.file_name().is_none() {
        return Err(format!("invalid output file path: {}", path.display()));
    }
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.is_dir()
    {
        return Err(format!(
            "output path {} is a directory",
            path.display()
        ));
    }
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if !parent.is_dir() {
        return Err(format!(
            "parent directory {} does not exist",
            parent.display()
        ));
    }
    Ok(())
}

fn open_private_exclusive(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

fn write_screenshot_atomic(path: &Path, png: &[u8]) -> Result<(), String> {
    validate_output_path(path)?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let pid = std::process::id();
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    let mut tmp_path = None;
    let mut tmp_file = None;
    for attempt in 0..32u32 {
        let candidate = parent.join(format!(".thurm-shot-{pid}-{ts}-{attempt}.tmp"));
        match open_private_exclusive(&candidate) {
            Ok(f) => {
                tmp_path = Some(candidate);
                tmp_file = Some(f);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "failed to create temp screenshot file {}: {e}",
                    candidate.display()
                ));
            }
        }
    }
    let tmp_path = tmp_path.ok_or("could not allocate unique temp screenshot filename")?;
    let mut file = tmp_file.expect("set together with tmp_path");

    let write_res = (|| -> std::io::Result<()> {
        file.write_all(png)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "failed writing screenshot {}: {e}",
            tmp_path.display()
        ));
    }
    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "failed moving screenshot into {}: {e}",
            path.display()
        ));
    }
    Ok(())
}

fn default_screenshots_dir() -> Result<PathBuf, String> {
    let base = thurm_config::default_socket_dir();
    thurm_config::ensure_private_dir(&base)
        .map_err(|e| format!("failed to prepare private runtime dir {}: {e}", base.display()))?;
    let dir = base.join("screenshots");
    thurm_config::ensure_private_dir(&dir)
        .map_err(|e| format!("failed to prepare screenshots dir {}: {e}", dir.display()))?;
    Ok(dir)
}

fn write_default_screenshot_in(dir: &Path, png: &[u8]) -> Result<PathBuf, String> {
    thurm_config::ensure_private_dir(dir)
        .map_err(|e| format!("failed to prepare screenshots dir {}: {e}", dir.display()))?;
    let pid = std::process::id();
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);

    for attempt in 0..64u32 {
        let name = if attempt == 0 {
            format!("shot-{pid}-{ts}.png")
        } else {
            format!("shot-{pid}-{ts}-{attempt}.png")
        };
        let candidate = dir.join(name);
        match open_private_exclusive(&candidate) {
            Ok(mut file) => {
                let res = (|| -> std::io::Result<()> {
                    file.write_all(png)?;
                    file.sync_all()?;
                    Ok(())
                })();
                drop(file);
                if let Err(e) = res {
                    let _ = std::fs::remove_file(&candidate);
                    return Err(format!(
                        "failed writing screenshot {}: {e}",
                        candidate.display()
                    ));
                }
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "failed creating screenshot {}: {e}",
                    candidate.display()
                ));
            }
        }
    }
    Err("could not allocate unique screenshot filename".into())
}

fn is_unsafe_display_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{0600}'..='\u{0605}'
                | '\u{061C}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FEFF}'
                | '\u{FFF9}'..='\u{FFFB}'
        )
}

fn sanitize_display(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c == '\n' || c == '\r' || c == '\t' {
            out.push(' ');
        } else if is_unsafe_display_char(c) {
            out.push_str(&format!("\\u{{{:04X}}}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

fn truncate_display(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_owned()
    } else if max_chars <= 1 {
        "…".to_owned()
    } else {
        let mut out: String = s.chars().take(max_chars - 1).collect();
        out.push('…');
        out
    }
}

fn format_list_human(resp: &Value) -> String {
    use std::fmt::Write;
    let items = resp
        .as_array()
        .or_else(|| resp.get("surfaces").and_then(Value::as_array));
    let Some(items) = items else {
        return String::new();
    };
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{:<14} {:<10} {:<10} {:<6} {:<36} TITLE",
        "ID", "MODE", "HOST", "PANE", "URL"
    );
    for item in items {
        let id = sanitize_display(item.get("id").and_then(Value::as_str).unwrap_or("-"));
        let raw_mode = item.get("mode").and_then(Value::as_str).unwrap_or("-");
        let minimized = item
            .get("minimized")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mode = if minimized && raw_mode == "float" {
            "float(min)".to_owned()
        } else {
            sanitize_display(raw_mode)
        };
        let host = item
            .get("host")
            .and_then(Value::as_str)
            .filter(|h| !h.is_empty())
            .map(sanitize_display)
            .unwrap_or_else(|| "local".to_owned());
        let pane = item
            .get("pane")
            .and_then(Value::as_u64)
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".to_owned());
        let url = item
            .get("logical_url")
            .or_else(|| item.get("url"))
            .and_then(Value::as_str)
            .map(sanitize_display)
            .unwrap_or_default();
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .map(sanitize_display)
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "{:<14} {:<10} {:<10} {:<6} {:<36} {}",
            truncate_display(&id, 14),
            truncate_display(&mode, 10),
            truncate_display(&host, 10),
            pane,
            truncate_display(&url, 36),
            truncate_display(&title, 60)
        );
    }
    out
}

fn format_console_human(resp: &Value) -> String {
    use std::fmt::Write;
    let entries = resp
        .get("entries")
        .and_then(Value::as_array)
        .or_else(|| resp.as_array());
    let Some(entries) = entries else {
        return String::new();
    };
    let mut out = String::new();
    for entry in entries {
        let level = entry
            .get("level")
            .and_then(Value::as_str)
            .unwrap_or("log")
            .to_ascii_uppercase();
        let message = sanitize_display(
            entry
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        );
        let source = entry
            .get("source")
            .and_then(Value::as_str)
            .map(sanitize_display)
            .unwrap_or_default();
        let line = entry.get("line").and_then(Value::as_u64).unwrap_or(0);
        if !source.is_empty() && line > 0 {
            let _ = writeln!(out, "[{level}] {message} ({source}:{line})");
        } else if !source.is_empty() {
            let _ = writeln!(out, "[{level}] {message} ({source})");
        } else {
            let _ = writeln!(out, "[{level}] {message}");
        }
    }
    out
}

fn format_network_human(resp: &Value) -> String {
    use std::fmt::Write;
    let entries = resp
        .get("entries")
        .and_then(Value::as_array)
        .or_else(|| resp.as_array());
    let Some(entries) = entries else {
        return String::new();
    };
    let mut out = String::new();
    for entry in entries {
        let method_str = sanitize_display(
            entry
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("GET"),
        );
        let status = entry
            .get("status")
            .and_then(Value::as_u64)
            .map(|s| s.to_string())
            .unwrap_or_else(|| "-".to_owned());
        let duration = entry
            .get("duration_ms")
            .or_else(|| entry.get("durationMs"))
            .and_then(|v| {
                v.as_u64()
                    .map(|n| n.to_string())
                    .or_else(|| v.as_f64().map(|f| format!("{:.0}", f.max(0.0))))
            })
            .unwrap_or_else(|| "0".to_owned());
        let rtype = sanitize_display(
            entry
                .get("resource_type")
                .or_else(|| entry.get("resourceType"))
                .and_then(Value::as_str)
                .unwrap_or("other"),
        );
        let url = sanitize_display(
            entry
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        );
        let err = entry
            .get("error")
            .and_then(Value::as_str)
            .filter(|e| !e.is_empty())
            .map(sanitize_display);
        match err {
            Some(e) => {
                let _ = writeln!(
                    out,
                    "{method_str} {status} {duration}ms {rtype} {url} [{e}]"
                );
            }
            None => {
                let _ = writeln!(out, "{method_str} {status} {duration}ms {rtype} {url}");
            }
        }
    }
    out
}

fn json_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "object",
        Value::Object(_) => "object",
    }
}

fn format_eval_human(resp: &Value) -> String {
    if let Some(obj) = resp.as_object()
        && obj.contains_key("value")
    {
        let val = &obj["value"];
        return match val {
            Value::String(s) => s.clone(),
            Value::Null => {
                if obj.get("type").and_then(Value::as_str) == Some("undefined") {
                    "undefined".to_owned()
                } else {
                    "null".to_owned()
                }
            }
            Value::Bool(b) => b.to_string(),
            Value::Number(n) => n.to_string(),
            other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
        };
    }
    match resp {
        Value::String(s) => s.clone(),
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
    }
}

fn is_wait_timeout_error(err: &ClientError) -> bool {
    match err {
        ClientError::Daemon(msg) => {
            msg == "the app did not answer"
                || msg.to_ascii_lowercase().contains("timed out")
                || msg.to_ascii_lowercase().contains("timeout")
        }
        _ => false,
    }
}

pub fn run(c: &Client, args: BrowserArgs, json_out: bool) -> crate::R {
    if let Some(ref id) = args.id {
        validate_browser_id(id)?;
    }
    let id = args.id;
    let pane = resolve_pane(args.pane);

    match args.action {
        BrowserCmd::Open {
            url,
            split,
            float,
            minimized,
            frame,
            tab,
            background,
            reuse,
            hide_address_bar,
            show_address_bar,
        } => {
            let url = validate_browser_url(&url)?;
            validate_open_placement(split, float, minimized, frame, tab)?;
            let hide_address_bar = if hide_address_bar {
                Some(true)
            } else if show_address_bar {
                Some(false)
            } else {
                None
            };
            let params = serde_json::to_value(ext::BrowserOpen {
                url,
                id,
                pane,
                split: split.map(|s| s.as_str().to_owned()),
                float,
                frame,
                minimized,
                tab,
                background,
                reuse,
                hide_address_bar,
                host: None,
            })?;
            let resp = cli_ext::call(c, method::BROWSER_OPEN, params)?;
            if json_out {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if let Some(bid) = resp.get("id").and_then(Value::as_str) {
                println!("{bid}");
            }
            Ok(ExitCode::SUCCESS)
        }
        BrowserCmd::Navigate { url } => {
            let url = validate_browser_url(&url)?;
            let params = serde_json::to_value(ext::BrowserNavigate { id, pane, url })?;
            let resp = cli_ext::call(c, method::BROWSER_NAVIGATE, params)?;
            if json_out {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            }
            Ok(ExitCode::SUCCESS)
        }
        BrowserCmd::Reload { hard } => {
            let params = serde_json::to_value(ext::BrowserReload { id, pane, hard })?;
            let resp = cli_ext::call(c, method::BROWSER_RELOAD, params)?;
            if json_out {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            }
            Ok(ExitCode::SUCCESS)
        }
        BrowserCmd::Close => {
            let params = serde_json::to_value(ext::BrowserTarget { id, pane })?;
            let resp = cli_ext::call(c, method::BROWSER_CLOSE, params)?;
            if json_out {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            }
            Ok(ExitCode::SUCCESS)
        }
        BrowserCmd::List => {
            let resp = cli_ext::call(c, method::BROWSER_LIST, json!({}))?;
            if json_out {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                print!("{}", format_list_human(&resp));
            }
            Ok(ExitCode::SUCCESS)
        }
        BrowserCmd::Screenshot {
            selector,
            full_page,
            output,
        } => {
            let stdout_dash = output.as_deref() == Some(Path::new("-"));
            if stdout_dash && json_out {
                return Err("cannot combine --output - with --json".into());
            }
            if stdout_dash && std::io::stdout().is_terminal() {
                return Err(
                    "refusing to write raw PNG bytes to a terminal; pass -o <path>".into(),
                );
            }
            if let Some(ref sel) = selector {
                validate_selector(sel)?;
            }
            if let Some(ref out_path) = output
                && !stdout_dash
            {
                validate_output_path(out_path)?;
            }

            let params = serde_json::to_value(ext::BrowserScreenshot {
                id,
                pane,
                selector,
                full_page,
            })?;
            let resp = cli_ext::call(c, method::BROWSER_SCREENSHOT, params)?;
            let png = decode_screenshot_png(&resp)?;

            if stdout_dash {
                let mut stdout = std::io::stdout().lock();
                stdout.write_all(&png)?;
                stdout.flush()?;
                return Ok(ExitCode::SUCCESS);
            }

            let saved_path = match output {
                Some(ref p) => {
                    write_screenshot_atomic(p, &png)?;
                    p.clone()
                }
                None => {
                    let dir = default_screenshots_dir()?;
                    write_default_screenshot_in(&dir, &png)?
                }
            };

            if json_out {
                let out = json!({
                    "path": saved_path,
                    "width": resp.get("width").cloned().unwrap_or(Value::Null),
                    "height": resp.get("height").cloned().unwrap_or(Value::Null),
                    "id": resp.get("id").cloned().unwrap_or(Value::Null),
                    "url": resp.get("url").cloned().unwrap_or(Value::Null),
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!("{}", saved_path.display());
            }
            Ok(ExitCode::SUCCESS)
        }
        BrowserCmd::Console {
            level,
            limit,
            clear,
        } => {
            let params = serde_json::to_value(ext::BrowserConsole {
                id,
                pane,
                level: level.map(|l| l.as_str().to_owned()),
                limit: limit.map(|l| l.clamp(1, 500)),
                clear,
            })?;
            let resp = cli_ext::call(c, method::BROWSER_CONSOLE, params)?;
            if json_out {
                let out = if resp.is_array() {
                    json!({ "entries": resp })
                } else {
                    resp
                };
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                print!("{}", format_console_human(&resp));
            }
            Ok(ExitCode::SUCCESS)
        }
        BrowserCmd::Network {
            status,
            failed,
            limit,
            clear,
        } => {
            if let Some(ref st) = status {
                validate_network_status(st)?;
            }
            let params = serde_json::to_value(ext::BrowserNetwork {
                id,
                pane,
                status,
                failed,
                limit: limit.map(|l| l.clamp(1, 500)),
                clear,
            })?;
            let resp = cli_ext::call(c, method::BROWSER_NETWORK, params)?;
            if json_out {
                let out = if resp.is_array() {
                    json!({ "entries": resp })
                } else {
                    resp
                };
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                print!("{}", format_network_human(&resp));
            }
            Ok(ExitCode::SUCCESS)
        }
        BrowserCmd::Eval { script } => {
            let script = read_eval_script(&script, std::io::stdin().lock())?;
            let params = serde_json::to_value(ext::BrowserEval { id, pane, script })?;
            let resp = cli_ext::call(c, method::BROWSER_EVAL, params)?;
            if json_out {
                let out = if resp.as_object().is_some_and(|o| o.contains_key("value")) {
                    resp
                } else {
                    json!({
                        "value": resp,
                        "type": json_type_name(&resp),
                    })
                };
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!("{}", format_eval_human(&resp));
            }
            Ok(ExitCode::SUCCESS)
        }
        BrowserCmd::Click { selector, timeout } => {
            validate_selector(&selector)?;
            let timeout_ms = timeout.map(|s| secs_to_timeout_ms(s, 0)).transpose()?;
            let params = serde_json::to_value(ext::BrowserClick {
                id,
                pane,
                selector,
                timeout_ms,
            })?;
            let resp = cli_ext::call(c, method::BROWSER_CLICK, params)?;
            if json_out {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            }
            if resp.get("clicked").and_then(Value::as_bool) == Some(false) {
                return Err("element click was not performed".into());
            }
            Ok(ExitCode::SUCCESS)
        }
        BrowserCmd::Wait {
            selector,
            visible,
            text,
            load,
            url,
            timeout,
        } => {
            if selector.is_none() && text.is_none() && !load && url.is_none() {
                return Err(
                    "wait requires at least one of --selector, --text, --load, or --url".into(),
                );
            }
            if let Some(ref sel) = selector {
                validate_selector(sel)?;
            }
            if let Some(ref t) = text
                && (t.is_empty() || t.len() > MAX_SELECTOR_BYTES)
            {
                return Err(format!("--text must be 1..={MAX_SELECTOR_BYTES} bytes").into());
            }
            if let Some(ref u) = url
                && (u.is_empty() || u.len() > MAX_SELECTOR_BYTES || u.chars().any(char::is_control))
            {
                return Err(format!(
                    "--url must be 1..={MAX_SELECTOR_BYTES} bytes without control characters"
                )
                .into());
            }
            let timeout_ms = timeout.map(|s| secs_to_timeout_ms(s, 1)).transpose()?;
            let params = serde_json::to_value(ext::BrowserWait {
                id,
                pane,
                selector,
                visible,
                text,
                load,
                url,
                timeout_ms,
            })?;
            match cli_ext::call(c, method::BROWSER_WAIT, params) {
                Ok(resp) => {
                    if json_out {
                        println!("{}", serde_json::to_string_pretty(&resp)?);
                    }
                    let satisfied = resp
                        .get("satisfied")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let timed_out = resp
                        .get("timed_out")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if !satisfied || timed_out {
                        if !json_out {
                            eprintln!("thurm: timed out");
                        }
                        Ok(ExitCode::from(124))
                    } else {
                        Ok(ExitCode::SUCCESS)
                    }
                }
                Err(e) => {
                    if let Some(ce) = e.downcast_ref::<ClientError>()
                        && is_wait_timeout_error(ce)
                    {
                        if json_out {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&json!({
                                    "satisfied": false,
                                    "timed_out": true,
                                }))?
                            );
                        } else {
                            eprintln!("thurm: timed out");
                        }
                        return Ok(ExitCode::from(124));
                    }
                    Err(e)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Cmd};
    use clap::Parser;

    #[test]
    fn parses_all_browser_subcommands_and_rejects_conflicting_placement() {
        let c = Cli::try_parse_from([
            "thurm",
            "browser",
            "open",
            "http://localhost:5173",
            "--id",
            "dev",
            "--pane",
            "7",
            "--split",
            "right",
            "--reuse",
            "--background",
        ])
        .unwrap();
        match c.cmd {
            Cmd::Browser(b) => {
                assert_eq!(b.id.as_deref(), Some("dev"));
                assert_eq!(b.pane, Some(7));
                match b.action {
                    BrowserCmd::Open {
                        url,
                        split,
                        reuse,
                        background,
                        ..
                    } => {
                        assert_eq!(url, "http://localhost:5173");
                        assert_eq!(split, Some(BrowserSplit::Right));
                        assert!(reuse);
                        assert!(background);
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
            _ => panic!("expected Browser"),
        }

        assert!(
            Cli::try_parse_from([
                "thurm",
                "browser",
                "open",
                "http://localhost:5173",
                "--split",
                "right",
                "--float"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "thurm",
                "browser",
                "open",
                "http://localhost:5173",
                "--split",
                "down",
                "--minimized"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "thurm",
                "browser",
                "open",
                "http://localhost:5173",
                "--split",
                "left",
                "--frame",
                "0.1,0.1,0.5,0.5"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "thurm",
                "browser",
                "open",
                "http://localhost:5173",
                "--split",
                "up",
                "--tab"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "thurm",
                "browser",
                "open",
                "http://localhost:5173",
                "--tab",
                "--float"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "thurm",
                "browser",
                "open",
                "http://localhost:5173",
                "--tab",
                "--minimized"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "thurm",
                "browser",
                "open",
                "http://localhost:5173",
                "--tab",
                "--frame",
                "0.1,0.1,0.5,0.5"
            ])
            .is_err()
        );
        // Valid floating combination.
        assert!(
            Cli::try_parse_from([
                "thurm",
                "browser",
                "open",
                "http://localhost:5173",
                "--float",
                "--minimized",
                "--frame",
                "0.1,0.1,0.5,0.5"
            ])
            .is_ok()
        );
    }

    #[test]
    fn eval_stdin_is_bounded_at_64kib() {
        let exact = vec![b'a'; MAX_EVAL_BYTES];
        let got = read_eval_script("-", &exact[..]).unwrap();
        assert_eq!(got.len(), MAX_EVAL_BYTES);

        let too_big = vec![b'a'; MAX_EVAL_BYTES + 1];
        let err = read_eval_script("-", &too_big[..]).unwrap_err();
        assert!(err.contains("64 KiB"), "{err}");

        assert!(read_eval_script("-", &b""[..]).is_err());
        assert!(read_eval_script("", &b""[..]).is_err());
    }

    #[test]
    fn screenshot_decode_caps_at_5_mib() {
        let ok_b64 = base64::engine::general_purpose::STANDARD.encode(b"png-bytes");
        let decoded = decode_screenshot_png(&json!({ "png_base64": ok_b64 })).unwrap();
        assert_eq!(decoded, b"png-bytes");

        let huge = vec![0u8; MAX_SCREENSHOT_PNG_BYTES + 1];
        let huge_b64 = base64::engine::general_purpose::STANDARD.encode(&huge);
        let err = decode_screenshot_png(&json!({ "png_base64": huge_b64 })).unwrap_err();
        assert!(err.contains("5 MiB") || err.contains("maximum"), "{err}");
    }

    #[test]
    fn default_screenshot_dir_and_atomic_write_enforce_0600_and_nofollow() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let base = std::env::temp_dir().join(format!("thurm-bshot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&base)
            .unwrap();

        let saved = write_default_screenshot_in(&base, b"\x89PNG\r\n\x1a\ntest").unwrap();
        let meta = std::fs::symlink_metadata(&saved).unwrap();
        assert!(meta.is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);

        // Atomic write via `-o` overwrites a symlink entry itself without writing through it.
        let target_secret = base.join("secret.txt");
        std::fs::write(&target_secret, b"keep-me").unwrap();
        let out_link = base.join("out.png");
        std::os::unix::fs::symlink(&target_secret, &out_link).unwrap();
        write_screenshot_atomic(&out_link, b"new-png").unwrap();
        assert_eq!(std::fs::read(&target_secret).unwrap(), b"keep-me");
        assert!(!std::fs::symlink_metadata(&out_link).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(&out_link).unwrap(), b"new-png");
        assert_eq!(
            std::fs::symlink_metadata(&out_link)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        // Open-permissions directory must be refused by ensure_private_dir.
        let open_dir = base.join("open");
        std::fs::create_dir(&open_dir).unwrap();
        std::fs::set_permissions(&open_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(write_default_screenshot_in(&open_dir, b"x").is_err());

        let _ = std::fs::remove_dir_all(&base);
    }
}
