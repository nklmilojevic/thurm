//! `thurm clip`: copy to and paste from the clipboard of the app showing this pane. Run under
//! the name of a clipboard tool (`pbcopy`, `pbpaste`, `xclip`, `xsel`, `wl-copy`, `wl-paste`,
//! a symlink `thurm remote doctor` installs), `thurm` acts as that tool.

use std::ffi::{OsStr, OsString};
use std::io::{IsTerminal, Read, Write};
use std::path::Path;
use std::process::{Command, ExitCode, ExitStatus, Stdio};

use clap::Subcommand;
use thurm_client::ClientError;
use thurm_proto::{
    CLIP_MAX, CLIP_PNG, CLIP_TARGETS, CLIP_TEXT, CLIP_TOOLS, PaneId, Request, Response,
};

const NO_CLIPBOARD_UI: &str = "no Thurm app that can share its clipboard is connected";
const SYSTEM_PBCOPY: &str = "/usr/bin/pbcopy";
const SYSTEM_PBPASTE: &str = "/usr/bin/pbpaste";

#[derive(Subcommand)]
pub enum ClipCmd {
    /// Copy standard input to the clipboard.
    Copy,
    /// Print the clipboard.
    Paste {
        /// text/plain, image/png, or TARGETS for the types it holds.
        #[arg(long = "type", value_name = "MIME", default_value = CLIP_TEXT)]
        mime: String,
    },
    /// Empty the clipboard.
    Clear,
}

/// What a tool's arguments ask for.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Copy {
        /// The text, when given as arguments (`wl-copy TEXT`) instead of on standard input.
        text: Option<String>,
        /// Drop one trailing newline.
        trim: bool,
        /// Echo the input to standard output too (`xclip -f`).
        echo: bool,
    },
    Paste {
        mime: String,
        /// Append a newline to text (`wl-paste` without `-n`).
        newline: bool,
    },
    /// Print the types the clipboard holds, in the tool's own terms.
    Types { xclip: bool },
    /// Print the clipboard's text, then copy standard input (`xsel` with both of its standard
    /// streams redirected and neither mode asked for), one trailing newline dropped with `trim`.
    PasteThenCopy { trim: bool },
    /// Empty the clipboard (`xsel --clear`, `wl-copy --clear`): no type left, not empty text.
    Clear,
    /// Print a usage line, do nothing else.
    Help(&'static str),
}

/// Whether `t` is `text/plain` in UTF-8, the text the app gives: no parameters, or a UTF-8
/// `charset` only (`text/plain;charset=utf-8`, any case, quoted or not).
fn utf8_text(t: &str) -> bool {
    let mut parts = t.split(';').map(str::trim);
    if !parts
        .next()
        .is_some_and(|m| m.eq_ignore_ascii_case(CLIP_TEXT))
    {
        return false;
    }
    parts.all(|p| match p.split_once('=') {
        Some((k, v)) if k.trim().eq_ignore_ascii_case("charset") => {
            let v = v.trim().trim_matches('"');
            v.eq_ignore_ascii_case("utf-8") || v.eq_ignore_ascii_case("utf8")
        }
        _ => false,
    })
}

/// The clipboard type `t` names, in the tools' various spellings. Text is UTF-8 only: X11's
/// STRING (Latin-1) and COMPOUND_TEXT, or another charset, would get bytes they cannot read.
fn mime(t: &str) -> Result<String, String> {
    match t {
        "text" | "TEXT" | "UTF8_STRING" => Ok(CLIP_TEXT.into()),
        t if utf8_text(t) => Ok(CLIP_TEXT.into()),
        t if t.eq_ignore_ascii_case(CLIP_PNG) => Ok(CLIP_PNG.into()),
        CLIP_TARGETS => Ok(CLIP_TARGETS.into()),
        t => Err(format!(
            "unsupported clipboard type {t} (text/plain in UTF-8, or image/png)"
        )),
    }
}

/// `xclip`'s options take any unambiguous prefix of at least their first letter.
fn xclip_opt(arg: &str) -> Option<&'static str> {
    let name = arg.strip_prefix('-')?;
    let name = name.strip_prefix('-').unwrap_or(name);
    if name.is_empty() {
        return None;
    }
    const OPTS: &[&str] = &[
        "selection",
        "in",
        "out",
        "target",
        "filter",
        "rmlastnl",
        "loops",
        "display",
        "quiet",
        "silent",
        "verbose",
        "noutf8",
        "help",
        "version",
        "sensitive",
        "wait",
    ];
    let mut found = OPTS.iter().filter(|o| o.starts_with(name));
    let first = found.next()?;
    // `-s` alone: xclip reads it as -selection.
    Some(if name == "s" { "selection" } else { first })
}

/// The value of option `opt`: the next argument, unless there is none or it is another option
/// (`xclip -selection -o` must not take `-o` for the selection and then copy).
fn operand<'a>(
    it: &mut std::slice::Iter<'a, String>,
    tool: &str,
    opt: &str,
) -> Result<&'a String, String> {
    match it.as_slice().first() {
        Some(v) if !v.starts_with('-') => Ok(it.next().expect("peeked")),
        _ => Err(format!("{tool}: {opt} needs a value")),
    }
}

/// Parses the arguments `tool` was run with (without its name).
///
/// `stdin_tty` and `stdout_tty` say whether those are terminals: `xsel` without a mode picks
/// one by them.
pub fn parse(
    tool: &str,
    args: &[String],
    stdin_tty: bool,
    stdout_tty: bool,
) -> Result<Action, String> {
    let mut it = args.iter();
    match tool {
        "pbcopy" | "pbpaste" => {
            let copy = tool == "pbcopy";
            while let Some(a) = it.next() {
                match a.as_str() {
                    // Only the general pasteboard is this Mac's clipboard: copying to the find
                    // or font one must not overwrite it.
                    "-pboard" => match operand(&mut it, tool, a)?.as_str() {
                        "general" => {}
                        other => {
                            return Err(format!(
                                "{tool}: only the general pasteboard is supported, not {other}"
                            ));
                        }
                    },
                    // Text only: a format asked for is not swapped for plain text.
                    "-Prefer" if !copy => match operand(&mut it, tool, a)?.as_str() {
                        "txt" => {}
                        other => {
                            return Err(format!(
                                "{tool}: only text (-Prefer txt) is supported, not {other}"
                            ));
                        }
                    },
                    "-help" => {
                        return Ok(Action::Help(if copy {
                            "pbcopy (thurm): [-pboard general] < text"
                        } else {
                            "pbpaste (thurm): [-pboard general] [-Prefer txt]"
                        }));
                    }
                    _ => return Err(format!("{tool}: unknown option {a}")),
                }
            }
            Ok(if copy {
                Action::Copy {
                    text: None,
                    trim: false,
                    echo: false,
                }
            } else {
                Action::Paste {
                    mime: CLIP_TEXT.into(),
                    newline: false,
                }
            })
        }
        "xclip" => {
            let (mut out, mut target, mut echo, mut trim) = (false, None, false, false);
            // xclip's own default is PRIMARY; the last -selection given is the one it uses.
            let mut selection: Option<String> = None;
            // A copy that should go away (after some pastes, a time or one paste): not done here.
            let mut expires = None;
            while let Some(a) = it.next() {
                match xclip_opt(a) {
                    Some("in") => out = false,
                    Some("out") => out = true,
                    Some("filter") => echo = true,
                    Some("rmlastnl") => trim = true,
                    Some("target") => target = Some(operand(&mut it, "xclip", a)?.clone()),
                    // Only the clipboard: PRIMARY or SECONDARY is not this Mac's clipboard, and
                    // must not be written over it or read from it.
                    Some("selection") => selection = Some(operand(&mut it, "xclip", a)?.clone()),
                    // Another X server's clipboard: not this Mac's, refused rather than served.
                    Some("display") => {
                        let display = operand(&mut it, "xclip", a)?;
                        return Err(format!("xclip: -display {display} is not supported"));
                    }
                    Some(opt @ ("loops" | "wait")) => {
                        if operand(&mut it, "xclip", a)? != "0" {
                            expires = Some(opt);
                        }
                    }
                    Some("sensitive") => expires = Some("sensitive"),
                    Some("quiet" | "silent" | "verbose") => {}
                    // xclip's STRING (Latin-1) target: the app has UTF-8 text only.
                    Some("noutf8") => {
                        return Err("xclip: -noutf8 is not supported: text is UTF-8".into());
                    }
                    Some("help" | "version") => {
                        return Ok(Action::Help(
                            "xclip (thurm): -i | -o [-selection c] [-t TYPE] [-f] [-r]",
                        ));
                    }
                    _ if !a.starts_with('-') => {
                        return Err("xclip: reading files is not supported; use stdin".into());
                    }
                    _ => return Err(format!("xclip: unknown option {a}")),
                }
            }
            match selection.as_deref() {
                Some(sel) if !sel.is_empty() && "clipboard".starts_with(sel) => {}
                Some(sel) => {
                    return Err(format!(
                        "xclip: only -selection clipboard is supported, not {sel}"
                    ));
                }
                None => {
                    return Err(
                        "xclip: only -selection clipboard is supported (the default is PRIMARY)"
                            .into(),
                    );
                }
            }
            if let (false, Some(opt)) = (out, expires) {
                return Err(format!(
                    "xclip: -{opt} is not supported: the copy would stay"
                ));
            }
            match (out, target.as_deref().map(mime).transpose()?) {
                (true, Some(t)) if t == CLIP_TARGETS => Ok(Action::Types { xclip: true }),
                (true, t) => Ok(Action::Paste {
                    mime: t.unwrap_or_else(|| CLIP_TEXT.into()),
                    newline: false,
                }),
                (false, Some(t)) if t != CLIP_TEXT => {
                    Err("xclip: only text can be copied to the clipboard".into())
                }
                (false, _) => Ok(Action::Copy {
                    text: None,
                    trim,
                    echo,
                }),
            }
        }
        "xsel" => {
            let (mut input, mut output, mut clear, mut trim) = (false, false, false, false);
            let mut timeout = false;
            let mut selection = 'p';
            while let Some(a) = it.next() {
                let flags: Vec<char> = match a.strip_prefix("--") {
                    Some(long) => vec![match long {
                        "input" => 'i',
                        "output" => 'o',
                        "clear" => 'c',
                        "delete" => 'd',
                        "append" => 'a',
                        "follow" => 'f',
                        "exchange" => 'x',
                        "trim" => 'T',
                        "clipboard" => 'b',
                        "primary" => 'p',
                        "secondary" => 's',
                        "keep" | "nodetach" | "verbose" | "zeroflush" => 'n',
                        "logfile" | "window-name" => 'l',
                        // Another X server's selections: not this Mac's clipboard.
                        "display" => return Err("xsel: --display is not supported".into()),
                        "selectionTimeout" => 't',
                        "help" | "version" => 'h',
                        _ => return Err(format!("xsel: unknown option {a}")),
                    }],
                    None => match a.strip_prefix('-') {
                        Some(short) if !short.is_empty() => short.chars().collect(),
                        _ => return Err(format!("xsel: unexpected argument {a}")),
                    },
                };
                for f in flags {
                    match f {
                        'i' => input = true,
                        'o' => output = true,
                        'c' | 'd' => clear = true,
                        'T' => trim = true,
                        // Not done here: refused rather than run as a plain copy.
                        'a' => return Err("xsel: --append is not supported".into()),
                        'f' => return Err("xsel: --follow is not supported".into()),
                        'x' => return Err("xsel: --exchange is not supported".into()),
                        // The selection: xsel's own default is PRIMARY, the last one named wins.
                        'b' | 'p' | 's' => selection = f,
                        'k' | 'n' | 'v' | 'z' => {}
                        'l' | 'w' => {
                            operand(&mut it, "xsel", a)?;
                        }
                        // The selection would go after this many milliseconds: not done here.
                        't' => {
                            if operand(&mut it, "xsel", a)? != "0" {
                                timeout = true;
                            }
                        }
                        'h' => return Ok(Action::Help("xsel (thurm): -b [-i | -o | -c]")),
                        _ => return Err(format!("xsel: unknown option -{f}")),
                    }
                }
            }
            if selection != 'b' {
                let name = if selection == 's' {
                    "SECONDARY"
                } else {
                    "PRIMARY"
                };
                return Err(format!(
                    "xsel: only --clipboard (-b) is supported, not {name} (xsel's default)"
                ));
            }
            if clear {
                return Ok(Action::Clear);
            }
            // As xsel does: the modes asked for; with none, output when standard output is not
            // a terminal and input when standard input is not (both when neither is), and output
            // from a terminal.
            let (output, input) = match (output, input) {
                (false, false) if stdin_tty && stdout_tty => (true, false),
                (false, false) => (!stdout_tty, !stdin_tty),
                asked => asked,
            };
            if input && timeout {
                return Err(
                    "xsel: --selectionTimeout is not supported: the copy would stay".into(),
                );
            }
            Ok(match (output, input) {
                (true, true) => Action::PasteThenCopy { trim },
                (true, false) => Action::Paste {
                    mime: CLIP_TEXT.into(),
                    newline: false,
                },
                _ => Action::Copy {
                    text: None,
                    trim,
                    echo: false,
                },
            })
        }
        "wl-copy" => {
            let (mut trim, mut clear, mut words) = (false, false, Vec::new());
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--" => {
                        words.extend(it.by_ref().cloned());
                        break;
                    }
                    "-n" | "--trim-newline" => trim = true,
                    "-c" | "--clear" => clear = true,
                    // The text would stay after its one paste: refused rather than ignored.
                    "-o" | "--paste-once" => {
                        return Err("wl-copy: --paste-once is not supported".into());
                    }
                    "-f" | "--foreground" | "--regular" => {}
                    // PRIMARY is not this Mac's clipboard: refused, not copied over it.
                    "-p" | "--primary" => {
                        return Err("wl-copy: --primary is not supported".into());
                    }
                    "-t" | "--type" => {
                        let t = mime(operand(&mut it, "wl-copy", a)?)?;
                        if t != CLIP_TEXT {
                            return Err("wl-copy: only text can be copied to the clipboard".into());
                        }
                    }
                    "-s" | "--seat" => {
                        operand(&mut it, "wl-copy", a)?;
                    }
                    "-h" | "--help" | "-v" | "--version" => {
                        return Ok(Action::Help("wl-copy (thurm): [-n] [TEXT...] or stdin"));
                    }
                    a if a.starts_with("--type=") => {
                        if mime(&a["--type=".len()..])? != CLIP_TEXT {
                            return Err("wl-copy: only text can be copied to the clipboard".into());
                        }
                    }
                    a if a.starts_with('-') && a.len() > 1 => {
                        return Err(format!("wl-copy: unknown option {a}"));
                    }
                    a => {
                        words.push(a.to_owned());
                        words.extend(it.by_ref().cloned());
                        break;
                    }
                }
            }
            if clear {
                return Ok(Action::Clear);
            }
            Ok(Action::Copy {
                text: (!words.is_empty()).then(|| words.join(" ")),
                trim,
                echo: false,
            })
        }
        "wl-paste" => {
            let (mut newline, mut list, mut target) = (true, false, None);
            while let Some(a) = it.next() {
                match a.as_str() {
                    "-n" | "--no-newline" => newline = false,
                    "-l" | "--list-types" => list = true,
                    "-p" | "--primary" => {
                        return Err("wl-paste: --primary is not supported".into());
                    }
                    "-t" | "--type" => target = Some(operand(&mut it, "wl-paste", a)?.clone()),
                    "-s" | "--seat" => {
                        operand(&mut it, "wl-paste", a)?;
                    }
                    "-w" | "--watch" => return Err("wl-paste: --watch is not supported".into()),
                    "-h" | "--help" | "-v" | "--version" => {
                        return Ok(Action::Help(
                            "wl-paste (thurm): [-n] [-l] [-t text/plain|image/png]",
                        ));
                    }
                    a if a.starts_with("--type=") => target = Some(a["--type=".len()..].into()),
                    a => return Err(format!("wl-paste: unexpected argument {a}")),
                }
            }
            if list {
                return Ok(Action::Types { xclip: false });
            }
            let mime = target.as_deref().map(mime).transpose()?;
            let mime = mime.unwrap_or_else(|| CLIP_TEXT.into());
            if mime == CLIP_TARGETS {
                return Ok(Action::Types { xclip: false });
            }
            Ok(Action::Paste {
                newline: newline && mime == CLIP_TEXT,
                mime,
            })
        }
        _ => Err(format!(
            "{tool} is not a clipboard tool thurm stands in for"
        )),
    }
}

/// The types the clipboard holds (the app's answer to [`CLIP_TARGETS`]), as the tool lists
/// them.
pub fn list_types(answer: &str, xclip: bool) -> String {
    let mut out = Vec::new();
    if xclip {
        out.push("TARGETS");
    }
    for t in answer.lines() {
        match t {
            CLIP_TEXT => {
                if xclip {
                    out.push("UTF8_STRING");
                }
                out.extend(["text/plain;charset=utf-8", CLIP_TEXT]);
            }
            CLIP_PNG => out.push(CLIP_PNG),
            _ => {}
        }
    }
    out.iter().map(|t| format!("{t}\n")).collect()
}

/// The tool's arguments as text, refused when one is not UTF-8, as text on standard input is:
/// `wl-copy` would copy a replacement character in place of its bytes.
fn utf8_args_ref(args: &[OsString]) -> Result<Vec<String>, String> {
    args.iter()
        .map(|a| {
            a.to_str()
                .map(str::to_owned)
                .ok_or_else(|| "only UTF-8 arguments are supported".to_string())
        })
        .collect()
}

#[cfg(test)]
fn utf8_args(args: Vec<OsString>) -> Result<Vec<String>, String> {
    utf8_args_ref(&args)
}

trait ClipClient {
    fn request(&self, req: Request) -> Result<Response, ClientError>;
}

impl ClipClient for std::sync::Arc<thurm_client::Client> {
    fn request(&self, req: Request) -> Result<Response, ClientError> {
        thurm_client::Client::request(self, req)
    }
}

struct ToolEnv<'a> {
    is_macos: bool,
    pane_id: Option<PaneId>,
    stdin_tty: bool,
    stdout_tty: bool,
    pbcopy_path: &'a Path,
    pbpaste_path: &'a Path,
    inherited_stdin_path: Option<&'a Path>,
}

fn is_connect_unreachable(err: &ClientError) -> bool {
    matches!(
        err,
        ClientError::Connect(_) | ClientError::Io(_) | ClientError::Disconnected
    )
}

fn is_no_clipboard_ui(err: &ClientError) -> bool {
    matches!(err, ClientError::Daemon(msg) if msg == NO_CLIPBOARD_UI)
}

fn exit_code_byte_from_status(status: ExitStatus) -> u8 {
    if status.success() {
        return 0;
    }
    if let Some(code) = status.code() {
        return u8::try_from(code).ok().filter(|&n| n != 0).unwrap_or(1);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128i32.saturating_add(sig).clamp(128, 255) as u8;
        }
    }
    1
}

fn run_fallback_inherited(
    bin: &Path,
    args: &[OsString],
    stdin_path: Option<&Path>,
) -> std::io::Result<ExitStatus> {
    let mut cmd = Command::new(bin);
    cmd.args(args);
    if let Some(path) = stdin_path {
        cmd.stdin(std::fs::File::open(path)?);
    }
    cmd.status()
}

fn run_fallback_piped(bin: &Path, args: &[OsString], bytes: &[u8]) -> std::io::Result<ExitStatus> {
    let mut child = Command::new(bin).args(args).stdin(Stdio::piped()).spawn()?;
    let mut write_err = None;
    if let Some(mut stdin) = child.stdin.take() {
        if let Err(e) = stdin.write_all(bytes)
            && e.kind() != std::io::ErrorKind::BrokenPipe
        {
            write_err = Some(e);
        }
        drop(stdin);
    }
    let status = child.wait()?;
    if let Some(e) = write_err {
        return Err(e);
    }
    Ok(status)
}

fn run_fallback_with_err(name: &str, res: std::io::Result<ExitStatus>, err: &mut impl Write) -> u8 {
    match res {
        Ok(status) => exit_code_byte_from_status(status),
        Err(e) => {
            let _ = writeln!(err, "{name}: {e}");
            1
        }
    }
}

fn no_pane_err() -> String {
    format!(
        "not running inside Thurm (no ${})",
        thurm_proto::ENV_PANE_ID
    )
}

fn run_tool_code_with<C: ClipClient>(
    argv0: &OsStr,
    args: &[OsString],
    env: ToolEnv<'_>,
    read_stdin_fn: &mut impl FnMut() -> Result<String, Box<dyn std::error::Error>>,
    connect: &mut impl FnMut() -> Result<C, ClientError>,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Option<u8> {
    let name = Path::new(argv0).file_name()?.to_str()?;
    if !CLIP_TOOLS.contains(&name) {
        return None;
    }
    let allow_fallback = env.is_macos && matches!(name, "pbcopy" | "pbpaste");
    let fallback_bin = if name == "pbcopy" {
        env.pbcopy_path
    } else {
        env.pbpaste_path
    };

    if allow_fallback && env.pane_id.is_none() {
        return Some(run_fallback_with_err(
            name,
            run_fallback_inherited(fallback_bin, args, env.inherited_stdin_path),
            err,
        ));
    }

    let action = match utf8_args_ref(args)
        .and_then(|str_args| parse(name, &str_args, env.stdin_tty, env.stdout_tty))
    {
        Ok(action) => action,
        Err(e) => {
            let _ = writeln!(err, "{name}: {e}");
            return Some(1);
        }
    };

    if allow_fallback {
        let pane = env.pane_id.expect("checked above");
        match action {
            Action::Help(usage) => {
                if let Err(e) = writeln!(out, "{usage}").and_then(|()| out.flush()) {
                    let _ = writeln!(err, "{name}: {e}");
                    return Some(1);
                }
                return Some(0);
            }
            Action::Copy {
                text: None,
                trim: false,
                echo: false,
            } => {
                let client = match connect() {
                    Ok(c) => c,
                    Err(e) if is_connect_unreachable(&e) => {
                        return Some(run_fallback_with_err(
                            name,
                            run_fallback_inherited(fallback_bin, args, env.inherited_stdin_path),
                            err,
                        ));
                    }
                    Err(e) => {
                        let _ = writeln!(err, "{name}: {e}");
                        return Some(1);
                    }
                };
                let text = match read_stdin_fn() {
                    Ok(t) => t,
                    Err(e) => {
                        let _ = writeln!(err, "{name}: {e}");
                        return Some(1);
                    }
                };
                let fallback_bytes = text.as_bytes().to_vec();
                match client.request(Request::ClipboardSet { pane, text }) {
                    Ok(_) => return Some(0),
                    Err(e) if is_no_clipboard_ui(&e) => {
                        return Some(run_fallback_with_err(
                            name,
                            run_fallback_piped(fallback_bin, args, &fallback_bytes),
                            err,
                        ));
                    }
                    Err(e) => {
                        let _ = writeln!(err, "{name}: {e}");
                        return Some(1);
                    }
                }
            }
            Action::Paste {
                mime,
                newline: false,
            } => {
                let client = match connect() {
                    Ok(c) => c,
                    Err(e) if is_connect_unreachable(&e) => {
                        return Some(run_fallback_with_err(
                            name,
                            run_fallback_inherited(fallback_bin, args, env.inherited_stdin_path),
                            err,
                        ));
                    }
                    Err(e) => {
                        let _ = writeln!(err, "{name}: {e}");
                        return Some(1);
                    }
                };
                match client.request(Request::ClipboardGet { pane, mime }) {
                    Ok(Response::ClipboardData { data }) => {
                        if let Err(e) = out.write_all(&data).and_then(|()| out.flush()) {
                            let _ = writeln!(err, "{name}: {e}");
                            return Some(1);
                        }
                        return Some(0);
                    }
                    Ok(other) => {
                        let _ = writeln!(err, "{name}: unexpected response {other:?}");
                        return Some(1);
                    }
                    Err(e) if is_no_clipboard_ui(&e) => {
                        return Some(run_fallback_with_err(
                            name,
                            run_fallback_inherited(fallback_bin, args, env.inherited_stdin_path),
                            err,
                        ));
                    }
                    Err(e) => {
                        let _ = writeln!(err, "{name}: {e}");
                        return Some(1);
                    }
                }
            }
            other => {
                return Some(
                    match perform_with(
                        other,
                        empty_is_nothing(name),
                        &mut || Ok(pane),
                        read_stdin_fn,
                        connect,
                        out,
                    ) {
                        Ok(()) => 0,
                        Err(e) => {
                            let _ = writeln!(err, "{name}: {e}");
                            1
                        }
                    },
                );
            }
        }
    }

    let mut pane_fn = || env.pane_id.ok_or_else(no_pane_err);
    Some(
        match perform_with(
            action,
            empty_is_nothing(name),
            &mut pane_fn,
            read_stdin_fn,
            connect,
            out,
        ) {
            Ok(()) => 0,
            Err(e) => {
                let _ = writeln!(err, "{name}: {e}");
                1
            }
        },
    )
}

/// `thurm` run as one of [`CLIP_TOOLS`]: `None` when `argv0` names none of them.
pub fn run_as_tool(argv0: &OsStr, args: Vec<OsString>) -> Option<ExitCode> {
    run_tool_code_with(
        argv0,
        &args,
        ToolEnv {
            is_macos: cfg!(target_os = "macos"),
            pane_id: pane().ok(),
            stdin_tty: std::io::stdin().is_terminal(),
            stdout_tty: std::io::stdout().is_terminal(),
            pbcopy_path: Path::new(SYSTEM_PBCOPY),
            pbpaste_path: Path::new(SYSTEM_PBPASTE),
            inherited_stdin_path: None,
        },
        &mut read_stdin,
        &mut || crate::connect(false),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    )
    .map(ExitCode::from)
}

/// `thurm clip ...`.
pub fn run(cmd: ClipCmd, remote: bool) -> Result<ExitCode, Box<dyn std::error::Error>> {
    if remote {
        return Err("clip works on this pane's own clipboard; drop --remote".into());
    }
    perform(
        match cmd {
            ClipCmd::Copy => Action::Copy {
                text: None,
                trim: false,
                echo: false,
            },
            ClipCmd::Paste { mime: m } => match mime(&m)? {
                t if t == CLIP_TARGETS => Action::Types { xclip: false },
                t => Action::Paste {
                    mime: t,
                    newline: false,
                },
            },
            ClipCmd::Clear => Action::Clear,
        },
        false,
    )?;
    Ok(ExitCode::SUCCESS)
}

fn pane() -> Result<PaneId, String> {
    std::env::var(thurm_proto::ENV_PANE_ID)
        .ok()
        .and_then(|v| v.parse().ok())
        .ok_or_else(no_pane_err)
}

fn read_stdin() -> Result<String, Box<dyn std::error::Error>> {
    let mut buf = Vec::new();
    std::io::stdin()
        .take(CLIP_MAX as u64 + 1)
        .read_to_end(&mut buf)?;
    if buf.len() > CLIP_MAX {
        return Err("the text is larger than 32 MiB".into());
    }
    Ok(String::from_utf8(buf).map_err(|_| "only UTF-8 text can be copied")?)
}

fn get_with<C: ClipClient>(
    connect: &mut impl FnMut() -> Result<C, ClientError>,
    pane: PaneId,
    mime: &str,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let c = connect()?;
    match c.request(Request::ClipboardGet {
        pane,
        mime: mime.into(),
    })? {
        Response::ClipboardData { data } => Ok(data),
        other => Err(format!("unexpected response {other:?}").into()),
    }
}

/// Copies `text` (one trailing newline dropped with `trim`) through `set`, then, with `echo`
/// (`xclip -f`), writes the input as it came, before any trim, to `out`: nothing when the copy
/// failed.
fn copy_then_echo(
    mut text: String,
    trim: bool,
    echo: bool,
    set: impl FnOnce(String) -> Result<(), Box<dyn std::error::Error>>,
    out: &mut impl Write,
) -> Result<(), Box<dyn std::error::Error>> {
    let copied = echo.then(|| text.clone());
    if trim && text.ends_with('\n') {
        text.pop();
    }
    set(text)?;
    if let Some(t) = copied {
        out.write_all(t.as_bytes())?;
    }
    Ok(())
}

/// Whether `tool` fails on empty text, as xclip and wl-paste do ("nothing is copied"), where
/// pbpaste and xsel print nothing and succeed.
fn empty_is_nothing(tool: &str) -> bool {
    matches!(tool, "xclip" | "wl-paste")
}

/// What a text paste prints: `data`, or an error when it is empty and `tool` says so for that.
fn pasted_text(data: Vec<u8>, empty_fails: bool) -> Result<Vec<u8>, String> {
    if data.is_empty() && empty_fails {
        Err("nothing to paste: the clipboard has no text".into())
    } else {
        Ok(data)
    }
}

fn perform_with<C: ClipClient>(
    action: Action,
    empty_fails: bool,
    pane_fn: &mut impl FnMut() -> Result<PaneId, String>,
    read_stdin_fn: &mut impl FnMut() -> Result<String, Box<dyn std::error::Error>>,
    connect: &mut impl FnMut() -> Result<C, ClientError>,
    out: &mut impl Write,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Action::PasteThenCopy { trim } = action {
        // The copy goes ahead though the paste failed (a refused read), as xsel's does.
        let pasted = perform_with(
            Action::Paste {
                mime: CLIP_TEXT.into(),
                newline: false,
            },
            empty_fails,
            pane_fn,
            read_stdin_fn,
            connect,
            out,
        );
        let copied = perform_with(
            Action::Copy {
                text: None,
                trim,
                echo: false,
            },
            empty_fails,
            pane_fn,
            read_stdin_fn,
            connect,
            out,
        );
        return pasted.and(copied);
    }
    match action {
        Action::Help(usage) => writeln!(out, "{usage}")?,
        Action::Copy { text, trim, echo } => {
            let pane = pane_fn()?;
            let text = match text {
                Some(t) => t,
                None => read_stdin_fn()?,
            };
            copy_then_echo(
                text,
                trim,
                echo,
                |text| {
                    connect()?.request(Request::ClipboardSet { pane, text })?;
                    Ok(())
                },
                out,
            )?;
        }
        Action::Paste { mime, newline } => {
            let mut data = get_with(connect, pane_fn()?, &mime)?;
            if mime == CLIP_TEXT {
                data = pasted_text(data, empty_fails)?;
            }
            if newline && !data.ends_with(b"\n") {
                data.push(b'\n');
            }
            out.write_all(&data)?;
        }
        Action::Types { xclip } => {
            let data = get_with(connect, pane_fn()?, CLIP_TARGETS)?;
            out.write_all(list_types(&String::from_utf8_lossy(&data), xclip).as_bytes())?;
        }
        Action::PasteThenCopy { .. } => unreachable!("handled above"),
        Action::Clear => {
            connect()?.request(Request::ClipboardClear { pane: pane_fn()? })?;
        }
    }
    out.flush()?;
    Ok(())
}

fn perform(action: Action, empty_fails: bool) -> Result<(), Box<dyn std::error::Error>> {
    let mut out = std::io::stdout().lock();
    perform_with(
        action,
        empty_fails,
        &mut pane,
        &mut read_stdin,
        &mut || crate::connect(false),
        &mut out,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(tool: &str, args: &[&str]) -> Result<Action, String> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        // Piped input, output to a terminal.
        parse(tool, &args, false, true)
    }

    fn copy() -> Action {
        Action::Copy {
            text: None,
            trim: false,
            echo: false,
        }
    }

    fn paste(mime: &str) -> Action {
        Action::Paste {
            mime: mime.into(),
            newline: false,
        }
    }

    #[test]
    fn pbcopy_and_pbpaste() {
        assert_eq!(p("pbcopy", &[]), Ok(copy()));
        assert_eq!(p("pbcopy", &["-pboard", "general"]), Ok(copy()));
        assert_eq!(p("pbpaste", &[]), Ok(paste(CLIP_TEXT)));
        assert_eq!(p("pbpaste", &["-Prefer", "txt"]), Ok(paste(CLIP_TEXT)));
        assert_eq!(
            p("pbpaste", &["-pboard", "general", "-Prefer", "txt"]),
            Ok(paste(CLIP_TEXT))
        );
        // Another pasteboard or format, or an option they do not have, is refused: pbcopy
        // -pboard find must not overwrite the clipboard, pbpaste -Prefer rtf not get text.
        for (tool, args) in [
            ("pbcopy", &["-pboard", "find"][..]),
            ("pbcopy", &["-pboard", "font"]),
            ("pbcopy", &["-Prefer", "txt"]),
            ("pbpaste", &["-pboard", "ruler"]),
            ("pbpaste", &["-Prefer", "rtf"]),
            ("pbpaste", &["-Prefer", "ps"]),
            ("pbpaste", &["-x"]),
            ("pbcopy", &["file.txt"]),
            ("pbcopy", &["-pboard"]),
        ] {
            assert!(p(tool, args).is_err(), "{tool} {args:?}");
        }
    }

    #[test]
    fn copies_that_would_expire_are_refused() {
        for args in [
            &["-loops", "1"][..],
            &["-i", "-wait", "500"],
            &["-sensitive"],
            &["-loops", "2", "-i"],
        ] {
            let e = xc(args).expect_err(&format!("{args:?}"));
            assert!(e.contains("not supported"), "{args:?}: {e}");
        }
        assert_eq!(xc(&["-loops", "0"]), Ok(copy()), "0: no limit");
        assert_eq!(
            xc(&["-o", "-loops", "1"]),
            Ok(paste(CLIP_TEXT)),
            "pastes have none"
        );
        let e = p("xsel", &["-bi", "-t", "1000"]).unwrap_err();
        assert!(e.contains("not supported"), "{e}");
        assert!(p("xsel", &["-bi", "--selectionTimeout", "5"]).is_err());
        assert_eq!(p("xsel", &["-bi", "-t", "0"]), Ok(copy()));
        assert_eq!(p("xsel", &["-bo", "-t", "1000"]), Ok(paste(CLIP_TEXT)));
        assert_eq!(p("xsel", &["-bi", "--logfile", "/tmp/x"]), Ok(copy()));
    }

    /// xclip with `-selection clipboard` before `args`.
    fn xc(args: &[&str]) -> Result<Action, String> {
        let mut all = vec!["-selection", "clipboard"];
        all.extend(args);
        p("xclip", &all)
    }

    #[test]
    fn only_the_clipboard_selection() {
        // PRIMARY and SECONDARY are not this Mac's clipboard: refused, to write and to read,
        // and so is xclip's and xsel's default, PRIMARY.
        for args in [
            &[][..],
            &["-i"],
            &["-o"],
            &["-selection", "primary", "-i"],
            &["-selection", "primary", "-o"],
            &["-sel", "p", "-o"],
            &["-selection", "secondary", "-i"],
            &["-selection", "s", "-o"],
            &["-selection", "bogus"],
            &["-selection", "clipboard", "-selection", "primary", "-o"],
        ] {
            assert!(p("xclip", args).is_err(), "xclip {args:?}");
        }
        // The last -selection is the one xclip uses.
        assert_eq!(
            p(
                "xclip",
                &["-selection", "primary", "-selection", "clipboard", "-o"]
            ),
            Ok(paste(CLIP_TEXT))
        );
        for sel in ["c", "cl", "clip", "clipboard"] {
            assert_eq!(
                p("xclip", &["-selection", sel, "-o"]),
                Ok(paste(CLIP_TEXT)),
                "{sel}"
            );
        }
        for args in [
            &["-i"][..],
            &["-o"],
            &["-p", "-i"],
            &["--primary", "--output"],
            &["-s", "-o"],
            &["--secondary", "--input"],
            &["-bp", "-i"],
        ] {
            let e = p("xsel", args).expect_err(&format!("xsel {args:?}"));
            assert!(e.contains("--clipboard"), "xsel {args:?}: {e}");
        }
        assert_eq!(
            p("xsel", &["-pb", "-o"]),
            Ok(paste(CLIP_TEXT)),
            "the last one named"
        );
        for (tool, opt) in [
            ("wl-copy", "-p"),
            ("wl-copy", "--primary"),
            ("wl-paste", "-p"),
            ("wl-paste", "--primary"),
        ] {
            let e = p(tool, &[opt]).expect_err(opt);
            assert!(e.contains("not supported"), "{tool} {opt}: {e}");
        }
    }

    #[test]
    fn text_is_utf8_only() {
        for t in [
            "text/plain",
            "TEXT/PLAIN",
            "text/plain;charset=utf-8",
            "text/plain; charset=UTF-8",
            "text/plain;charset=\"utf8\"",
            "UTF8_STRING",
            "TEXT",
            "text",
        ] {
            assert_eq!(mime(t).as_deref(), Ok(CLIP_TEXT), "{t}");
        }
        // Another encoding would get UTF-8 bytes it reads wrong.
        for t in [
            "text/plain;charset=iso-8859-1",
            "text/plain;charset=utf-16",
            "text/plain;format=flowed",
            "text/plainx",
            "STRING",
            "COMPOUND_TEXT",
        ] {
            assert!(mime(t).is_err(), "{t}");
        }
        assert!(xc(&["-o", "-t", "text/plain;charset=iso-8859-1"]).is_err());
        for args in [&["-noutf8"][..], &["-o", "-noutf8"], &["-i", "-noutf8"]] {
            let e = xc(args).expect_err(&format!("{args:?}"));
            assert!(e.contains("-noutf8"), "{args:?}: {e}");
        }
        assert!(p("wl-paste", &["-t", "STRING"]).is_err());
        assert!(p("wl-copy", &["--type", "text/plain;charset=latin1"]).is_err());
    }

    #[test]
    fn xclip() {
        assert!(p("xclip", &[]).is_err(), "PRIMARY by default");
        assert_eq!(p("xclip", &["-selection", "clipboard"]), Ok(copy()));
        assert_eq!(p("xclip", &["-sel", "c", "-i"]), Ok(copy()));
        assert_eq!(
            p("xclip", &["-quiet", "-i", "-selection", "clipboard"]),
            Ok(copy())
        );
        assert_eq!(
            p("xclip", &["-selection", "clipboard", "-o"]),
            Ok(paste(CLIP_TEXT))
        );
        assert_eq!(xc(&["-out"]), Ok(paste(CLIP_TEXT)));
        assert_eq!(
            p(
                "xclip",
                &["-selection", "clipboard", "-t", "image/png", "-o"]
            ),
            Ok(paste(CLIP_PNG))
        );
        assert_eq!(
            p("xclip", &["-selection", "clipboard", "-t", "TARGETS", "-o"]),
            Ok(Action::Types { xclip: true })
        );
        assert_eq!(xc(&["-o", "-target", "UTF8_STRING"]), Ok(paste(CLIP_TEXT)));
        assert_eq!(
            xc(&["-f", "-r"]),
            Ok(Action::Copy {
                text: None,
                trim: true,
                echo: true
            })
        );
        assert!(p("xclip", &["-t", "image/png", "-i"]).is_err());
        assert!(p("xclip", &["-t"]).is_err());
        assert!(p("xclip", &["file.txt"]).is_err());
        assert!(p("xclip", &["-bogus"]).is_err());
    }

    #[test]
    fn options_without_their_value_are_refused() {
        for (tool, args) in [
            ("xclip", &["-selection"][..]),
            ("xclip", &["-selection", "-o"]),
            ("xclip", &["-display"]),
            ("xclip", &["-loops", "-i"]),
            ("xclip", &["-o", "-t"]),
            ("xclip", &["-t", "-o"]),
            ("xsel", &["-l"]),
            ("xsel", &["--logfile", "-o"]),
            ("xsel", &["-bt", "-o"]),
            ("wl-copy", &["--type"]),
            ("wl-copy", &["-t", "-n"]),
            ("wl-copy", &["--seat", "-n"]),
            ("wl-paste", &["--type", "-n"]),
            ("wl-paste", &["-s"]),
        ] {
            let e = p(tool, args).expect_err(&format!("{tool} {args:?}"));
            assert!(e.contains("needs a value"), "{tool} {args:?}: {e}");
        }
        assert_eq!(p("xclip", &["-selection", "c", "-o"]), Ok(paste(CLIP_TEXT)));
        assert_eq!(p("xsel", &["-l", "/tmp/log", "-bo"]), Ok(paste(CLIP_TEXT)));
        assert_eq!(p("wl-paste", &["-s", "seat0"]).map(|_| ()), Ok(()));
    }

    #[test]
    fn the_filter_echoes_the_input_once_it_is_copied() {
        let mut out = Vec::new();
        let failed = super::copy_then_echo(
            "hi\n".into(),
            true,
            true,
            |_| Err("refused".into()),
            &mut out,
        );
        assert!(failed.is_err());
        assert!(out.is_empty(), "a failed copy echoes nothing");

        let mut copied = None;
        super::copy_then_echo(
            "hi\n".into(),
            true,
            true,
            |t| {
                copied = Some(t);
                Ok(())
            },
            &mut out,
        )
        .unwrap();
        assert_eq!(copied.as_deref(), Some("hi"));
        assert_eq!(
            out, b"hi\n",
            "the input as it came, as xclip -f -r echoes it"
        );

        let mut out = Vec::new();
        super::copy_then_echo("x".into(), false, false, |_| Ok(()), &mut out).unwrap();
        assert!(out.is_empty(), "no echo without -f");
    }

    #[test]
    fn xsel() {
        assert_eq!(p("xsel", &["-b", "-i"]), Ok(copy()));
        assert_eq!(p("xsel", &["-bi"]), Ok(copy()));
        assert_eq!(p("xsel", &["--clipboard", "--input"]), Ok(copy()));
        assert_eq!(p("xsel", &["-b", "-o"]), Ok(paste(CLIP_TEXT)));
        assert_eq!(p("xsel", &["-ob"]), Ok(paste(CLIP_TEXT)));
        assert_eq!(
            p("xsel", &["--clipboard", "--output"]),
            Ok(paste(CLIP_TEXT))
        );
        assert_eq!(p("xsel", &["-bc"]), Ok(Action::Clear));
        assert_eq!(p("xsel", &["--clipboard", "--delete"]), Ok(Action::Clear));
        // --trim drops the input's trailing newline, in either mode that copies.
        let trimmed = Action::Copy {
            text: None,
            trim: true,
            echo: false,
        };
        assert_eq!(
            p("xsel", &["--clipboard", "--input", "--trim"]),
            Ok(trimmed)
        );
        assert_eq!(
            parse("xsel", &["-b".into(), "--trim".into()], false, false),
            Ok(Action::PasteThenCopy { trim: true })
        );
        // What the shim cannot do is refused, not run as a plain copy.
        for opt in [
            "-a",
            "--append",
            "-f",
            "--follow",
            "-x",
            "--exchange",
            "-bia",
        ] {
            let e = p("xsel", &[opt]).expect_err(opt);
            assert!(e.contains("not supported"), "{opt}: {e}");
        }
        // Neither -i nor -o: input when stdin is piped, output from a terminal.
        assert_eq!(p("xsel", &["-b"]), Ok(copy()));
        assert_eq!(
            parse("xsel", &["-b".to_string()], true, true),
            Ok(paste(CLIP_TEXT))
        );
        // Without a mode, by which standard streams are terminals (stdin, stdout).
        let b = ["-b".to_string()];
        assert_eq!(
            parse("xsel", &b, true, false),
            Ok(paste(CLIP_TEXT)),
            "> file"
        );
        assert_eq!(parse("xsel", &b, false, true), Ok(copy()), "piped in");
        assert_eq!(
            parse("xsel", &b, false, false),
            Ok(Action::PasteThenCopy { trim: false }),
            "both redirected: the old selection out, then the new one in"
        );
        // A mode asked for is the only one, whatever the streams.
        assert_eq!(parse("xsel", &["-bi".into()], false, false), Ok(copy()));
        assert_eq!(
            parse("xsel", &["-bo".into()], false, false),
            Ok(paste(CLIP_TEXT))
        );
        assert_eq!(
            parse("xsel", &["-b".into(), "-i".into(), "-o".into()], true, true),
            Ok(Action::PasteThenCopy { trim: false })
        );
        assert!(p("xsel", &["-q"]).is_err());
    }

    /// An empty clipboard: pbpaste and xsel print nothing and succeed, xclip and wl-paste say
    /// there is nothing, as each does.
    #[test]
    fn empty_text_per_tool() {
        for tool in ["pbpaste", "xsel"] {
            assert_eq!(
                pasted_text(Vec::new(), empty_is_nothing(tool)),
                Ok(Vec::new()),
                "{tool}"
            );
        }
        for tool in ["xclip", "wl-paste"] {
            assert!(
                pasted_text(Vec::new(), empty_is_nothing(tool)).is_err(),
                "{tool}"
            );
        }
        assert_eq!(pasted_text(b"x".to_vec(), true), Ok(b"x".to_vec()));
    }

    /// A tool told to use another X server is refused, not given this Mac's clipboard.
    #[test]
    fn another_display_is_refused() {
        for args in [&["-display", ":1", "-o"][..], &["-d", ":1", "-i"]] {
            let e = xc(args).expect_err(&format!("{args:?}"));
            assert!(e.contains("not supported"), "{args:?}: {e}");
        }
        let e = p("xsel", &["-b", "--display", ":1", "-o"]).unwrap_err();
        assert!(e.contains("not supported"), "{e}");
    }

    #[test]
    fn arguments_must_be_utf8() {
        use std::os::unix::ffi::OsStringExt;
        let bad = std::ffi::OsString::from_vec(vec![0xff]);
        let e = utf8_args(vec!["--".into(), bad]).unwrap_err();
        assert!(e.contains("UTF-8"), "{e}");
        assert_eq!(
            utf8_args(vec!["-n".into(), "héllo".into()]),
            Ok(vec!["-n".to_string(), "héllo".to_string()])
        );
    }

    #[test]
    fn wl_copy() {
        assert_eq!(p("wl-copy", &[]), Ok(copy()));
        // An explicit empty argument copies empty text; a bare `--` reads standard input.
        let text = |t: &str| Action::Copy {
            text: Some(t.into()),
            trim: false,
            echo: false,
        };
        assert_eq!(p("wl-copy", &[""]), Ok(text("")));
        assert_eq!(p("wl-copy", &["--", ""]), Ok(text("")));
        assert_eq!(p("wl-copy", &["--"]), Ok(copy()));
        assert_eq!(
            p("wl-copy", &["-n", "hello", "world"]),
            Ok(Action::Copy {
                text: Some("hello world".into()),
                trim: true,
                echo: false
            })
        );
        assert_eq!(
            p("wl-copy", &["--", "-n"]),
            Ok(Action::Copy {
                text: Some("-n".into()),
                trim: false,
                echo: false
            })
        );
        assert_eq!(p("wl-copy", &["--type", "text/plain"]), Ok(copy()));
        assert_eq!(
            p("wl-copy", &["--type=text/plain;charset=utf-8"]),
            Ok(copy())
        );
        assert_eq!(p("wl-copy", &["--clear"]), Ok(Action::Clear));
        assert_eq!(p("wl-copy", &["-c"]), Ok(Action::Clear));
        for opt in ["-o", "--paste-once"] {
            let e = p("wl-copy", &[opt]).expect_err(opt);
            assert!(e.contains("not supported"), "{opt}: {e}");
        }
        assert!(p("wl-copy", &["--type", "image/png"]).is_err());
        assert!(p("wl-copy", &["--bogus"]).is_err());
    }

    #[test]
    fn wl_paste() {
        assert_eq!(
            p("wl-paste", &[]),
            Ok(Action::Paste {
                mime: CLIP_TEXT.into(),
                newline: true
            })
        );
        assert_eq!(p("wl-paste", &["-n"]), Ok(paste(CLIP_TEXT)));
        assert_eq!(p("wl-paste", &["--type", "image/png"]), Ok(paste(CLIP_PNG)));
        assert_eq!(p("wl-paste", &["-t", "text"]).map(|_| ()), Ok(()));
        assert_eq!(
            p("wl-paste", &["--list-types"]),
            Ok(Action::Types { xclip: false })
        );
        assert_eq!(p("wl-paste", &["-l"]), Ok(Action::Types { xclip: false }));
        assert!(p("wl-paste", &["--watch", "cat"]).is_err());
        assert!(p("wl-paste", &["--type", "image/jpeg"]).is_err());
    }

    #[test]
    fn types_in_each_tools_terms() {
        let answer = format!("{CLIP_TEXT}\n{CLIP_PNG}\n");
        assert_eq!(
            list_types(&answer, true),
            "TARGETS\nUTF8_STRING\ntext/plain;charset=utf-8\ntext/plain\nimage/png\n"
        );
        assert_eq!(
            list_types(&answer, false),
            "text/plain;charset=utf-8\ntext/plain\nimage/png\n"
        );
        assert_eq!(list_types(CLIP_PNG, false), "image/png\n");
        assert_eq!(list_types("", false), "");
    }

    #[test]
    fn only_tool_names_switch_modes() {
        for t in CLIP_TOOLS {
            let args: Vec<String> = match *t {
                "xclip" => vec!["-selection".into(), "clipboard".into()],
                "xsel" => vec!["-b".into()],
                _ => vec![],
            };
            assert!(parse(t, &args, false, true).is_ok(), "{t}");
        }
        assert!(parse("thurm", &[], false, true).is_err());
    }

    type MockHandler = fn(Request) -> Result<Response, ClientError>;
    type MockConnectResult = Result<MockClient<MockHandler>, ClientError>;

    struct MockClient<F>(std::cell::RefCell<F>);

    impl<F: FnMut(Request) -> Result<Response, ClientError>> ClipClient for MockClient<F> {
        fn request(&self, req: Request) -> Result<Response, ClientError> {
            (self.0.borrow_mut())(req)
        }
    }

    fn write_exec_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn pbcopy_pbpaste_fallback_triggers_on_macos() {
        use std::os::unix::ffi::OsStringExt;

        let dir = std::env::temp_dir().join(format!("thurm-clip-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let pbcopy_log = dir.join("pbcopy.log");
        let pbcopy_stdin = dir.join("pbcopy.stdin");
        let inherited_input = dir.join("inherited.stdin");
        let pbpaste_log = dir.join("pbpaste.log");
        let pbcopy_bin = dir.join("pbcopy");
        let pbpaste_bin = dir.join("pbpaste");

        std::fs::write(&inherited_input, b"raw\xffstdin\n").unwrap();
        write_exec_script(
            &pbcopy_bin,
            &format!(
                "printf 'args:%s\\n' \"$*\" >> '{}'\ncat > '{}'",
                pbcopy_log.display(),
                pbcopy_stdin.display()
            ),
        );
        write_exec_script(
            &pbpaste_bin,
            &format!("printf 'args:%s\\n' \"$*\" >> '{}'", pbpaste_log.display()),
        );

        let make_env = |pane_id| ToolEnv {
            is_macos: true,
            pane_id,
            stdin_tty: false,
            stdout_tty: true,
            pbcopy_path: &pbcopy_bin,
            pbpaste_path: &pbpaste_bin,
            inherited_stdin_path: Some(&inherited_input),
        };

        // 1. Outside Thurm (pane_id = None): falls back immediately before utf8_args/parse/stdin,
        // preserving native flags, non-UTF-8 args, and raw inherited stdin.
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut connect_called = false;
        let mut stdin_called = false;
        let raw_bad = OsString::from_vec(vec![b'a', 0xff]);
        let code = run_tool_code_with(
            OsStr::new("pbcopy"),
            &[OsString::from("-pboard"), OsString::from("find"), raw_bad],
            make_env(None),
            &mut || {
                stdin_called = true;
                Ok(String::new())
            },
            &mut || -> MockConnectResult {
                connect_called = true;
                unreachable!("must not connect outside Thurm")
            },
            &mut out,
            &mut err,
        );
        assert_eq!(code, Some(0));
        assert!(!connect_called);
        assert!(!stdin_called);
        assert!(err.is_empty());
        assert!(pbcopy_log.exists());
        assert_eq!(std::fs::read(&pbcopy_stdin).unwrap(), b"raw\xffstdin\n");

        let _ = std::fs::remove_file(&pbcopy_log);
        let _ = std::fs::remove_file(&pbcopy_stdin);

        // 2. Inside Thurm: `-help` prints Thurm usage and exits 0 without connecting or falling back.
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_tool_code_with(
            OsStr::new("pbcopy"),
            &[OsString::from("-help")],
            make_env(Some(7)),
            &mut || unreachable!("must not read stdin for -help"),
            &mut || -> MockConnectResult { unreachable!("must not connect for -help") },
            &mut out,
            &mut err,
        );
        assert_eq!(code, Some(0));
        assert!(String::from_utf8_lossy(&out).contains("pbcopy (thurm):"));
        assert!(!pbcopy_log.exists());

        // 3. Inside Thurm: invalid args fail without falling back.
        for bad_args in [
            vec![OsString::from("-pboard"), OsString::from("find")],
            vec![OsString::from_vec(vec![0xff])],
        ] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_tool_code_with(
                OsStr::new("pbcopy"),
                &bad_args,
                make_env(Some(7)),
                &mut || unreachable!(),
                &mut || -> MockConnectResult { unreachable!() },
                &mut out,
                &mut err,
            );
            assert_eq!(code, Some(1));
            assert!(!err.is_empty());
            assert!(!pbcopy_log.exists());
        }

        // 4. Daemon unreachable on connect (Connect / Io / Disconnected): falls back BEFORE reading stdin.
        for connect_err in [
            ClientError::Connect("no such file".into()),
            ClientError::Io(std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                "refused",
            )),
            ClientError::Disconnected,
        ] {
            let _ = std::fs::remove_file(&pbcopy_log);
            let _ = std::fs::remove_file(&pbcopy_stdin);
            let _ = std::fs::remove_file(&pbpaste_log);
            let mut out = Vec::new();
            let mut err = Vec::new();
            let mut stdin_read = false;
            let code = run_tool_code_with(
                OsStr::new("pbcopy"),
                &[OsString::from("-pboard"), OsString::from("general")],
                make_env(Some(7)),
                &mut || {
                    stdin_read = true;
                    Ok("unused".into())
                },
                &mut || -> MockConnectResult {
                    Err(match &connect_err {
                        ClientError::Connect(s) => ClientError::Connect(s.clone()),
                        ClientError::Io(io) => {
                            ClientError::Io(std::io::Error::new(io.kind(), io.to_string()))
                        }
                        ClientError::Disconnected => ClientError::Disconnected,
                        _ => unreachable!(),
                    })
                },
                &mut out,
                &mut err,
            );
            assert_eq!(code, Some(0));
            assert!(
                !stdin_read,
                "must not consume stdin before unreachable fallback"
            );
            assert!(err.is_empty());
            assert_eq!(
                std::fs::read_to_string(&pbcopy_log).unwrap().trim(),
                "args:-pboard general"
            );
            assert_eq!(std::fs::read(&pbcopy_stdin).unwrap(), b"raw\xffstdin\n");

            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_tool_code_with(
                OsStr::new("pbpaste"),
                &[OsString::from("-Prefer"), OsString::from("txt")],
                make_env(Some(7)),
                &mut || unreachable!(),
                &mut || -> MockConnectResult {
                    Err(match &connect_err {
                        ClientError::Connect(s) => ClientError::Connect(s.clone()),
                        ClientError::Io(io) => {
                            ClientError::Io(std::io::Error::new(io.kind(), io.to_string()))
                        }
                        ClientError::Disconnected => ClientError::Disconnected,
                        _ => unreachable!(),
                    })
                },
                &mut out,
                &mut err,
            );
            assert_eq!(code, Some(0));
            assert!(err.is_empty());
            assert_eq!(
                std::fs::read_to_string(&pbpaste_log).unwrap().trim(),
                "args:-Prefer txt"
            );
        }

        // 5. Daemon connected, returns NO_CLIPBOARD_UI: pbcopy pipes buffered bytes, pbpaste delegates.
        let _ = std::fs::remove_file(&pbcopy_log);
        let _ = std::fs::remove_file(&pbcopy_stdin);
        let _ = std::fs::remove_file(&pbpaste_log);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let payload = "hello café\nline 2";
        let code = run_tool_code_with(
            OsStr::new("pbcopy"),
            &[OsString::from("-pboard"), OsString::from("general")],
            make_env(Some(7)),
            &mut || Ok(payload.to_owned()),
            &mut || {
                Ok(MockClient(std::cell::RefCell::new(|_req| {
                    Err(ClientError::Daemon(NO_CLIPBOARD_UI.into()))
                })))
            },
            &mut out,
            &mut err,
        );
        assert_eq!(code, Some(0));
        assert!(err.is_empty());
        assert_eq!(
            std::fs::read_to_string(&pbcopy_log).unwrap().trim(),
            "args:-pboard general"
        );
        assert_eq!(std::fs::read_to_string(&pbcopy_stdin).unwrap(), payload);

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_tool_code_with(
            OsStr::new("pbpaste"),
            &[],
            make_env(Some(7)),
            &mut || unreachable!(),
            &mut || {
                Ok(MockClient(std::cell::RefCell::new(|_req| {
                    Err(ClientError::Daemon(NO_CLIPBOARD_UI.into()))
                })))
            },
            &mut out,
            &mut err,
        );
        assert_eq!(code, Some(0));
        assert!(err.is_empty());
        assert!(pbpaste_log.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pbcopy_broken_pipe_and_exit_codes_are_handled_cleanly() {
        use std::os::unix::process::ExitStatusExt;

        let dir = std::env::temp_dir().join(format!("thurm-clip-exit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Child closes stdin immediately and exits 7 without reading a large payload (BrokenPipe).
        let pbcopy_early = dir.join("pbcopy-early");
        write_exec_script(&pbcopy_early, "exec <&- 2>/dev/null; exit 7");
        let pbpaste_sig = dir.join("pbpaste-sig");
        write_exec_script(&pbpaste_sig, "kill -9 $$");

        let large_payload = "x".repeat(512 * 1024);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_tool_code_with(
            OsStr::new("pbcopy"),
            &[],
            ToolEnv {
                is_macos: true,
                pane_id: Some(9),
                stdin_tty: false,
                stdout_tty: true,
                pbcopy_path: &pbcopy_early,
                pbpaste_path: &pbpaste_sig,
                inherited_stdin_path: Some(Path::new("/dev/null")),
            },
            &mut || Ok(large_payload.clone()),
            &mut || {
                Ok(MockClient(std::cell::RefCell::new(|_req| {
                    Err(ClientError::Daemon(NO_CLIPBOARD_UI.into()))
                })))
            },
            &mut out,
            &mut err,
        );
        assert_eq!(code, Some(7), "child exit code preserved");
        assert!(
            err.is_empty(),
            "must not emit duplicate stderr: {}",
            String::from_utf8_lossy(&err)
        );

        // Signal termination maps to 128 + signal without duplicate stderr.
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_tool_code_with(
            OsStr::new("pbpaste"),
            &[],
            ToolEnv {
                is_macos: true,
                pane_id: Some(9),
                stdin_tty: false,
                stdout_tty: true,
                pbcopy_path: &pbcopy_early,
                pbpaste_path: &pbpaste_sig,
                inherited_stdin_path: Some(Path::new("/dev/null")),
            },
            &mut || unreachable!(),
            &mut || {
                Ok(MockClient(std::cell::RefCell::new(|_req| {
                    Err(ClientError::Daemon(NO_CLIPBOARD_UI.into()))
                })))
            },
            &mut out,
            &mut err,
        );
        assert_eq!(code, Some(128 + 9));
        assert!(err.is_empty());

        // Direct ExitStatus -> u8 mapping checks.
        assert_eq!(exit_code_byte_from_status(ExitStatus::from_raw(0)), 0);
        assert_eq!(
            exit_code_byte_from_status(ExitStatus::from_raw(42 << 8)),
            42
        );
        assert_eq!(exit_code_byte_from_status(ExitStatus::from_raw(9)), 137);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn policy_denials_and_other_tools_never_fall_back() {
        let dir = std::env::temp_dir().join(format!("thurm-clip-deny-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let marker = dir.join("fallback-ran");
        let fake_pbcopy = dir.join("pbcopy");
        let fake_pbpaste = dir.join("pbpaste");
        for bin in [&fake_pbcopy, &fake_pbpaste] {
            write_exec_script(bin, &format!("touch '{}'", marker.display()));
        }

        let policy_and_daemon_errors = [
            "copies to the clipboard are off on this host (terminal.osc52)",
            "pastes from the clipboard are off on this host (terminal.osc52)",
            "the Thurm app did not take it: this Mac's terminal.osc52 does not allow copies from this host",
            "the clipboard was not shared: it has nothing of that type",
            "more than one Thurm app is connected and none has shown this pane since: show it in the one whose clipboard to use",
            "the Thurm app did not answer in time",
            "the Thurm app disconnected",
            "the Thurm app left",
            "no such pane",
            "the text is larger than 32 MiB",
            "only UTF-8 text can be copied",
            "clipboard tools are for programs on this machine",
            "too many clipboard requests are waiting",
            "too much clipboard data is on its way already; try again in a moment",
        ];

        for tool in ["pbcopy", "pbpaste"] {
            for msg in policy_and_daemon_errors {
                let mut out = Vec::new();
                let mut err = Vec::new();
                let code = run_tool_code_with(
                    OsStr::new(tool),
                    &[],
                    ToolEnv {
                        is_macos: true,
                        pane_id: Some(7),
                        stdin_tty: false,
                        stdout_tty: true,
                        pbcopy_path: &fake_pbcopy,
                        pbpaste_path: &fake_pbpaste,
                        inherited_stdin_path: Some(Path::new("/dev/null")),
                    },
                    &mut || Ok("hi".into()),
                    &mut || {
                        Ok(MockClient(std::cell::RefCell::new(move |_req| {
                            Err(ClientError::Daemon(msg.to_owned()))
                        })))
                    },
                    &mut out,
                    &mut err,
                );
                assert_eq!(code, Some(1), "{tool} {msg}");
                assert!(!marker.exists(), "{tool} fell back on policy error: {msg}");
                assert!(String::from_utf8_lossy(&err).contains(msg));
            }

            // Timeout, QueueFull, and Disconnected mid-request never fall back.
            for req_err in ["timeout", "queue_full", "disconnected"] {
                let mut out = Vec::new();
                let mut err = Vec::new();
                let code = run_tool_code_with(
                    OsStr::new(tool),
                    &[],
                    ToolEnv {
                        is_macos: true,
                        pane_id: Some(7),
                        stdin_tty: false,
                        stdout_tty: true,
                        pbcopy_path: &fake_pbcopy,
                        pbpaste_path: &fake_pbpaste,
                        inherited_stdin_path: Some(Path::new("/dev/null")),
                    },
                    &mut || Ok("hi".into()),
                    &mut || {
                        Ok(MockClient(std::cell::RefCell::new(
                            move |_req| match req_err {
                                "timeout" => Err(ClientError::Timeout),
                                "queue_full" => Err(ClientError::QueueFull),
                                "disconnected" => Err(ClientError::Disconnected),
                                _ => unreachable!(),
                            },
                        )))
                    },
                    &mut out,
                    &mut err,
                );
                assert_eq!(code, Some(1), "{tool} {req_err}");
                assert!(!marker.exists(), "{tool} fell back on {req_err}");
            }

            // Connect errors other than Connect/Io/Disconnected never fall back.
            for conn_err in ["timeout", "queue_full", "daemon"] {
                let mut out = Vec::new();
                let mut err = Vec::new();
                let code = run_tool_code_with(
                    OsStr::new(tool),
                    &[],
                    ToolEnv {
                        is_macos: true,
                        pane_id: Some(7),
                        stdin_tty: false,
                        stdout_tty: true,
                        pbcopy_path: &fake_pbcopy,
                        pbpaste_path: &fake_pbpaste,
                        inherited_stdin_path: Some(Path::new("/dev/null")),
                    },
                    &mut || Ok("hi".into()),
                    &mut || -> MockConnectResult {
                        Err(match conn_err {
                            "timeout" => ClientError::Timeout,
                            "queue_full" => ClientError::QueueFull,
                            "daemon" => ClientError::Daemon("protocol mismatch".into()),
                            _ => unreachable!(),
                        })
                    },
                    &mut out,
                    &mut err,
                );
                assert_eq!(code, Some(1));
                assert!(!marker.exists());
            }

            // Non-macOS never falls back even when outside Thurm or with NO_CLIPBOARD_UI.
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_tool_code_with(
                OsStr::new(tool),
                &[],
                ToolEnv {
                    is_macos: false,
                    pane_id: None,
                    stdin_tty: false,
                    stdout_tty: true,
                    pbcopy_path: &fake_pbcopy,
                    pbpaste_path: &fake_pbpaste,
                    inherited_stdin_path: Some(Path::new("/dev/null")),
                },
                &mut || Ok("hi".into()),
                &mut || -> MockConnectResult { unreachable!() },
                &mut out,
                &mut err,
            );
            assert_eq!(code, Some(1));
            assert!(!marker.exists());

            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_tool_code_with(
                OsStr::new(tool),
                &[],
                ToolEnv {
                    is_macos: false,
                    pane_id: Some(7),
                    stdin_tty: false,
                    stdout_tty: true,
                    pbcopy_path: &fake_pbcopy,
                    pbpaste_path: &fake_pbpaste,
                    inherited_stdin_path: Some(Path::new("/dev/null")),
                },
                &mut || Ok("hi".into()),
                &mut || {
                    Ok(MockClient(std::cell::RefCell::new(|_req| {
                        Err(ClientError::Daemon(NO_CLIPBOARD_UI.into()))
                    })))
                },
                &mut out,
                &mut err,
            );
            assert_eq!(code, Some(1));
            assert!(!marker.exists());
        }

        // xclip/xsel/wl-copy/wl-paste NEVER fall back even on macOS.
        for (tool, args) in [
            (
                "xclip",
                vec![OsString::from("-selection"), OsString::from("clipboard")],
            ),
            ("xsel", vec![OsString::from("-bi")]),
            ("wl-copy", vec![]),
            ("wl-paste", vec![]),
        ] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_tool_code_with(
                OsStr::new(tool),
                &args,
                ToolEnv {
                    is_macos: true,
                    pane_id: None,
                    stdin_tty: false,
                    stdout_tty: true,
                    pbcopy_path: &fake_pbcopy,
                    pbpaste_path: &fake_pbpaste,
                    inherited_stdin_path: Some(Path::new("/dev/null")),
                },
                &mut || Ok("hi".into()),
                &mut || -> MockConnectResult { unreachable!() },
                &mut out,
                &mut err,
            );
            assert_eq!(code, Some(1), "{tool}");
            assert!(!marker.exists(), "{tool} must never fall back");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
